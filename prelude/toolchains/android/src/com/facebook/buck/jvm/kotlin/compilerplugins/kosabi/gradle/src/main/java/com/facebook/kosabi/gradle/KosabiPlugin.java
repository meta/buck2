/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

package com.facebook.kosabi.gradle;

import java.io.File;
import java.util.ArrayList;
import java.util.List;
import java.util.Set;
import org.gradle.api.Plugin;
import org.gradle.api.Project;
import org.gradle.api.artifacts.Configuration;
import org.gradle.api.artifacts.component.ProjectComponentIdentifier;
import org.gradle.api.attributes.LibraryElements;
import org.gradle.api.file.FileCollection;
import org.gradle.api.model.ObjectFactory;
import org.gradle.api.tasks.SourceSet;
import org.gradle.api.tasks.SourceSetContainer;
import org.gradle.api.tasks.TaskProvider;
import org.gradle.api.tasks.compile.CompileOptions;
import org.gradle.api.tasks.compile.JavaCompile;
import org.gradle.jvm.tasks.Jar;
import org.jetbrains.kotlin.gradle.dsl.KotlinJvmCompilerOptions;
import org.jetbrains.kotlin.gradle.dsl.KotlinJvmProjectExtension;
import org.jetbrains.kotlin.gradle.plugin.KotlinPluginWrapperKt;
import org.jetbrains.kotlin.gradle.tasks.KotlinJvmCompile;

/**
 * PoC: Kosabi (Kotlin source-only ABI) for Gradle.
 *
 * <p>Per Kotlin/JVM module it registers {@code kosabiAbi}, which builds the module's ABI jar from
 * its sources and external jars only (no sibling-module outputs), and publishes that jar as a
 * secondary variant of {@code apiElements}. Consumers request that variant on their {@code
 * compileClasspath} (unless {@code kosabi.consume=false}), so a consumer's compile waits for the
 * producer's cheap ABI task, not for the producer's full compile. Runtime classpaths are unchanged.
 */
public abstract class KosabiPlugin implements Plugin<Project> {
  public static final String KOSABI_ABI = "kosabi-abi";
  public static final String KOSABI_ALIASES = "kosabi-aliases";

  /** The ABI as a jar, for Kosabi's own tasks: stubsgen reads sibling declarations from jars. */
  public static final String KOSABI_ABI_JAR = "kosabi-abi-jar";

  /**
   * Wave 1 of mode "wave": a module's draft ABI, flat and tolerant (Kosabi draft=true). Wave-2 ABIs
   * compile against the siblings' drafts, so no ABI waits for another ABI. A module without a draft
   * offers its real ABI here.
   */
  public static final String KOSABI_DRAFT_JAR = "kosabi-draft-jar";

  /**
   * Mode "wave[N]" publishes levels 1..MAX_LEVEL; level k of a module with N levels is its draft k
   * (k < N) or its ABI.
   */
  public static final int MAX_LEVEL = 3;

  static String level(int k) {
    return "kosabi-level-" + k;
  }

  @javax.inject.Inject
  protected abstract ObjectFactory getObjects();

  @Override
  public void apply(Project project) {
    KosabiExtension ext = project.getExtensions().create("kosabi", KosabiExtension.class);
    ext.getEnabled()
        .convention(
            project
                .getProviders()
                .gradleProperty("kosabi.enabled")
                .map(Boolean::parseBoolean)
                .orElse(true));
    ext.getConsume()
        .convention(
            project
                .getProviders()
                .gradleProperty("kosabi.consume")
                .map(Boolean::parseBoolean)
                .orElse(true));
    // Unset: each module's mode comes from kosabi-modes.properties (default "flat").
    ext.getMode().convention(project.getProviders().gradleProperty("kosabi.mode"));
    // Keep the compiler's application environment between in-process compilations; without it
    // every kotlinc call rebuilds it under a global lock.
    if (System.getProperty("kotlin.environment.keepalive") == null) {
      System.setProperty("kotlin.environment.keepalive", "true");
    }
    ext.getPluginDir()
        .convention(
            project
                .getLayout()
                .getProjectDirectory()
                .dir(project.getProviders().gradleProperty("kosabi.pluginDir").orElse(".")));
    project
        .getDependencies()
        .getAttributesSchema()
        .attribute(
            LibraryElements.LIBRARY_ELEMENTS_ATTRIBUTE,
            s -> {
              s.getCompatibilityRules().add(KosabiCompatibilityRule.class);
              s.getDisambiguationRules().add(KosabiDisambiguationRule.class);
            });
    project
        .getPluginManager()
        .withPlugin(
            "org.jetbrains.kotlin.jvm", p -> project.afterEvaluate(pr -> configure(pr, ext)));
  }

  static List<java.io.File> lines(java.io.File f) {
    try {
      List<java.io.File> out = new java.util.ArrayList<>();
      if (f.isFile())
        for (String l : java.nio.file.Files.readAllLines(f.toPath()))
          if (!l.isBlank()) out.add(new java.io.File(l.strip()));
      return out;
    } catch (java.io.IOException e) {
      throw new java.io.UncheckedIOException(e);
    }
  }

  private void configure(Project project, KosabiExtension ext) {
    if (!ext.getEnabled().get()) {
      return;
    }
    SourceSet main = project.getExtensions().getByType(SourceSetContainer.class).getByName("main");
    boolean hasJava = !main.getJava().matching(f -> f.include("**/*.java")).isEmpty();
    KotlinJvmProjectExtension kotlin =
        project.getExtensions().getByType(KotlinJvmProjectExtension.class);
    FileCollection kotlinSources =
        kotlin.getSourceSets().getByName("main").getKotlin().matching(f -> f.include("**/*.kt"));

    // Consumers: compile against Kosabi ABIs of sibling modules (falls back to classes/jar).
    // With kosabi.consume=false the ABI tasks stay registered and publishing, but consumers
    // keep the real classes; the ABI tasks then run only when the graph requests them.
    Configuration compileClasspath = project.getConfigurations().getByName("compileClasspath");
    if (ext.getConsume().get()) {
      compileClasspath
          .getAttributes()
          .attribute(
              LibraryElements.LIBRARY_ELEMENTS_ATTRIBUTE,
              getObjects().named(LibraryElements.class, KOSABI_ABI));
    }

    // Every Kotlin module publishes its public typealiases for flat consumers.
    TaskProvider<KosabiAliasesTask> aliases =
        project
            .getTasks()
            .register(
                "kosabiAliases",
                KosabiAliasesTask.class,
                t -> {
                  t.getSources().from(kotlinSources);
                  if (hasJava) {
                    t.getJavaSources().from(main.getJava().matching(f -> f.include("**/*.java")));
                  }
                  t.getOutputDir()
                      .set(project.getLayout().getBuildDirectory().dir("kosabi/aliases"));
                });
    project
        .getConfigurations()
        .getByName("apiElements")
        .getOutgoing()
        .getVariants()
        .create(
            "kosabiAliases",
            v -> {
              v.getAttributes()
                  .attribute(
                      LibraryElements.LIBRARY_ELEMENTS_ATTRIBUTE,
                      getObjects().named(LibraryElements.class, KOSABI_ALIASES));
              v.artifact(
                  aliases.flatMap(KosabiAliasesTask::getOutputDir), a -> a.setType("directory"));
            });

    // flat: Kosabi source-only ABI from sources + external jars (no wait on siblings).
    // header: kotlinc -Xheader-mode against the siblings' ABIs (a chain of cheap steps).
    // class: no ABI task; consumers wait for the full compile (Buck: abi_generation_mode =
    // "class").
    String mode = ext.getMode().isPresent() ? ext.getMode().get() : moduleMode(project);
    // standin: flat, with the siblings' sources standing in for their ABIs (Kosabi standInSources).
    boolean standInMode = mode.equals("standin");
    if (standInMode) mode = "flat";
    // flatsi[:<dep>,<dep>]: flat with stubs, plus the sibling source files listed in
    // kosabi-standins/<project path>.txt as stand-ins (only the declarations the module needs).
    java.io.File standInList = null;
    if (mode.equals("flatsi") || mode.startsWith("flatsi:")) {
      standInList =
          project
              .getRootProject()
              .file("kosabi-standins/" + project.getPath().substring(1).replace(':', '_') + ".txt");
      mode = mode.equals("flatsi") ? "flat" : "flat:" + mode.substring("flatsi:".length());
    }
    final java.io.File selectedStandIns = standInList;
    // flat:<dep>,<dep>: flat, plus the ABIs of the listed siblings (the ones its kept bodies
    // reference), so it waits for those ABIs only.
    Set<String> sourceOnlyAbiDeps = new java.util.HashSet<>(ext.getSourceOnlyAbiDeps().get());
    if (mode.startsWith("flat:")) {
      for (String dep : mode.substring("flat:".length()).split(",")) {
        if (!dep.isBlank()) sourceOnlyAbiDeps.add(":" + dep.strip());
      }
      mode = "flat";
    }
    // A module without Kotlin sources has nothing for Kosabi to generate: kosabiAbi would be
    // skipped as NO-SOURCE and its variant would publish an empty ABI, hiding the module's Java
    // classes from every consumer. Its consumers read the class ABI instead.
    if (mode.equals("class") || kotlinSources.isEmpty()) {
      project.getLogger().info("kosabi: {} keeps the class ABI", project.getPath());
      return;
    }

    boolean headerMode = mode.equals("header");
    // wave[N] (N = 2..MAX_LEVEL+1, "wave" = 2): N levels. Level 1 is a tolerant flat draft (waits
    // for
    // nothing); level k is chained against the siblings' level k-1; level N is the real ABI.
    int levels =
        mode.equals("wave")
            ? 2
            : mode.matches("wave[2-9]") ? Integer.parseInt(mode.substring(4)) : 1;
    if (levels > MAX_LEVEL + 1)
      throw new org.gradle.api.GradleException("kosabi: at most wave" + (MAX_LEVEL + 1));
    boolean waveMode = levels > 1;
    // chained: Kosabi against the siblings' ABIs (Buck: every dep in source_only_abi_deps).
    boolean fullClasspath = headerMode || mode.equals("chained") || waveMode;
    // Flat modes read each sibling's mode: only siblings with a Kosabi ABI are stubbed; the
    // others stay on the classpath as their real class jars.
    java.util.Properties siblingModes = fullClasspath ? null : modesFile(project);
    FileCollection depAliases =
        fullClasspath
            ? project.files()
            : compileClasspath
                .getIncoming()
                .artifactView(
                    v -> {
                      // Artifact selection among apiElements' secondary variants, as for the ABI.
                      v.attributes(
                          a ->
                              a.attribute(
                                  LibraryElements.LIBRARY_ELEMENTS_ATTRIBUTE,
                                  getObjects().named(LibraryElements.class, KOSABI_ALIASES)));
                      // The listed siblings' ABIs carry their typealiases, and so do the class
                      // jars of the siblings without a Kosabi ABI: neither needs alias summaries.
                      v.componentFilter(
                          id ->
                              id instanceof ProjectComponentIdentifier
                                  && !sourceOnlyAbiDeps.contains(
                                      ((ProjectComponentIdentifier) id).getProjectPath())
                                  && hasKosabiAbi(
                                      siblingModes,
                                      ((ProjectComponentIdentifier) id).getProjectPath()));
                      v.lenient(true);
                    })
                .getFiles();
    FileCollection reducedClasspath =
        compileClasspath
            .getIncoming()
            .artifactView(
                v -> {
                  v.attributes(
                      a ->
                          a.attribute(
                              LibraryElements.LIBRARY_ELEMENTS_ATTRIBUTE,
                              getObjects()
                                  .named(
                                      LibraryElements.class,
                                      waveMode ? level(levels - 1) : KOSABI_ABI_JAR)));
                  if (!fullClasspath) {
                    v.componentFilter(
                        id ->
                            !(id instanceof ProjectComponentIdentifier)
                                || sourceOnlyAbiDeps.contains(
                                    ((ProjectComponentIdentifier) id).getProjectPath())
                                || !hasKosabiAbi(
                                    siblingModes,
                                    ((ProjectComponentIdentifier) id).getProjectPath()));
                  }
                })
            .getFiles();

    // Complete when the reduced classpath keeps every sibling of the resolved graph: as its
    // ABI when listed, or as its class jar when it has no Kosabi ABI.
    String self = project.getPath();
    org.gradle.api.provider.Provider<Boolean> completeClasspath =
        fullClasspath
            ? project.provider(() -> true)
            : compileClasspath
                .getIncoming()
                .getResolutionResult()
                .getRootComponent()
                .map(
                    root -> {
                      Set<String> siblings = new java.util.HashSet<>();
                      collectProjects(root, siblings, new java.util.HashSet<>());
                      siblings.remove(self);
                      for (String s : siblings) {
                        if (!sourceOnlyAbiDeps.contains(s) && hasKosabiAbi(siblingModes, s)) {
                          return false;
                        }
                      }
                      return true;
                    });

    String kotlinVersion =
        compilerVersion(
            KotlinPluginWrapperKt.getKotlinPluginVersion(project),
            project.getProviders().gradleProperty("kosabi.compilerClasspath").getOrNull());
    Configuration compiler =
        project
            .getConfigurations()
            .detachedConfiguration(
                project
                    .getDependencies()
                    .create("org.jetbrains.kotlin:kotlin-compiler-embeddable:" + kotlinVersion));

    TaskProvider<KotlinJvmCompile> compileKotlin =
        project.getTasks().named("compileKotlin", KotlinJvmCompile.class);

    // kosabi.maxParallelAbis=N: at most N Kosabi ABI tasks of the build run at once (unset: no
    // bound).
    org.gradle.api.provider.Provider<KosabiAbiSlots> abiSlots =
        KosabiAbiSlots.register(
            project.getGradle().getSharedServices(),
            KosabiAbiSlots.parse(
                project.getProviders().gradleProperty(KosabiAbiSlots.PROPERTY).getOrNull()));
    org.gradle.api.Action<KosabiAbiTask> base =
        t -> {
          if (abiSlots != null) t.usesService(abiSlots);
          t.setGroup("kosabi");
          t.getSources().from(kotlinSources);
          if (hasJava) {
            t.getJavaSources().from(main.getJava().matching(f -> f.include("**/*.java")));
          }
          t.getJavacArgs()
              .set(
                  project.provider(
                      () ->
                          hasJava
                              ? javacArgs(
                                  project.getTasks().named("compileJava", JavaCompile.class).get())
                              : List.of()));
          // Plugin jars also on the worker classpath: -Xplugin loaders delegate parent-first,
          // so plugin classes (and the kotlin-reflect they bundle) load and JIT once.
          t.getCompilerClasspath()
              .from(
                  compiler,
                  ext.getPluginDir().file("stubsgen_k2.jar"),
                  ext.getPluginDir().file("k2-jvm-abi-gen.jar"));
          t.getMode().set(headerMode ? "header" : "kosabi");
          t.getJavaAbi()
              .set(project.getProviders().gradleProperty("kosabi.javaAbi").orElse("javac"));
          t.getIsolation()
              .set(project.getProviders().gradleProperty("kosabi.isolation").orElse("daemon"));
          t.getStubsgenPlugin().set(ext.getPluginDir().file("stubsgen_k2.jar"));
          t.getAbiGenPlugin().set(ext.getPluginDir().file("k2-jvm-abi-gen.jar"));
          // project.provider, not compileKotlin.map: a value mapped from the task would
          // make kosabiAbi depend on compileKotlin and serialize the graph again.
          t.getCompilerArgs()
              .set(project.provider(() -> compilerArgs(compileKotlin.get().getCompilerOptions())));
        };

    List<TaskProvider<KosabiAbiTask>> drafts = new ArrayList<>();
    TaskProvider<KosabiAbiTask> draftTask =
        !waveMode
            ? null
            : project
                .getTasks()
                .register(
                    "kosabiDraft1",
                    KosabiAbiTask.class,
                    t -> {
                      base.execute(t);
                      t.setDescription("Wave 1: this module's draft ABI, flat and tolerant.");
                      t.getClasspath()
                          .from(
                              compileClasspath
                                  .getIncoming()
                                  .artifactView(
                                      v -> {
                                        v.attributes(
                                            a ->
                                                a.attribute(
                                                    LibraryElements.LIBRARY_ELEMENTS_ATTRIBUTE,
                                                    getObjects()
                                                        .named(
                                                            LibraryElements.class,
                                                            KOSABI_ABI_JAR)));
                                        v.componentFilter(
                                            id -> !(id instanceof ProjectComponentIdentifier));
                                      })
                                  .getFiles());
                      t.getDepAliases()
                          .from(
                              compileClasspath
                                  .getIncoming()
                                  .artifactView(
                                      v -> {
                                        v.attributes(
                                            a ->
                                                a.attribute(
                                                    LibraryElements.LIBRARY_ELEMENTS_ATTRIBUTE,
                                                    getObjects()
                                                        .named(
                                                            LibraryElements.class,
                                                            KOSABI_ALIASES)));
                                        v.componentFilter(
                                            id -> id instanceof ProjectComponentIdentifier);
                                        v.lenient(true);
                                      })
                                  .getFiles());
                      t.getCompleteClasspath().set(false);
                      t.getStandIns().set(false);
                      t.getDraft().set(true);
                      t.getAbiJar()
                          .set(project.getLayout().getBuildDirectory().file("kosabi/draft.jar"));
                      t.getAbiDir()
                          .set(project.getLayout().getBuildDirectory().dir("kosabi/draft-classes"));
                      t.getWorkDir()
                          .set(project.getLayout().getBuildDirectory().dir("kosabi/draft-work"));
                    });
    if (waveMode) drafts.add(draftTask);
    for (int k = 2; k < levels; k++) {
      final int lv = k;
      FileCollection prev =
          compileClasspath
              .getIncoming()
              .artifactView(
                  v ->
                      v.attributes(
                          a ->
                              a.attribute(
                                  LibraryElements.LIBRARY_ELEMENTS_ATTRIBUTE,
                                  getObjects().named(LibraryElements.class, level(lv - 1)))))
              .getFiles();
      drafts.add(
          project
              .getTasks()
              .register(
                  "kosabiDraft" + k,
                  KosabiAbiTask.class,
                  t -> {
                    base.execute(t);
                    t.setDescription(
                        "Level "
                            + lv
                            + ": draft ABI against the siblings' level "
                            + (lv - 1)
                            + ".");
                    t.getClasspath().from(prev);
                    t.getCompleteClasspath().set(true);
                    t.getStandIns().set(false);
                    t.getDraft().set(true);
                    t.getFallbackJar().set(drafts.get(lv - 2).flatMap(KosabiAbiTask::getAbiJar));
                    t.getAbiJar()
                        .set(
                            project
                                .getLayout()
                                .getBuildDirectory()
                                .file("kosabi/draft" + lv + ".jar"));
                    t.getAbiDir()
                        .set(
                            project
                                .getLayout()
                                .getBuildDirectory()
                                .dir("kosabi/draft" + lv + "-classes"));
                    t.getWorkDir()
                        .set(
                            project
                                .getLayout()
                                .getBuildDirectory()
                                .dir("kosabi/draft" + lv + "-work"));
                  }));
    }

    TaskProvider<KosabiAbiTask> abiTask =
        project
            .getTasks()
            .register(
                "kosabiAbi",
                KosabiAbiTask.class,
                t -> {
                  base.execute(t);
                  t.setDescription("Builds this module's Kotlin source-only ABI jar with Kosabi.");
                  t.getClasspath().from(reducedClasspath);
                  t.getDepAliases().from(depAliases);
                  if (selectedStandIns != null) {
                    t.getStandInList().set(selectedStandIns);
                    t.getStandInFiles()
                        .from(project.provider(() -> KosabiPlugin.lines(selectedStandIns)));
                  }
                  t.getCompleteClasspath().set(completeClasspath);
                  t.getStandIns()
                      .set(
                          standInMode
                              ? project.getProviders().provider(() -> true)
                              : project
                                  .getProviders()
                                  .gradleProperty("kosabi.standIns")
                                  .map(Boolean::parseBoolean)
                                  .orElse(false));
                  // kosabi.draft=true (diagnostic builds): every ABI is a tolerant draft whose
                  // warnings
                  // list what keeps the module from a correct flat ABI.
                  t.getDraft()
                      .set(
                          project
                              .getProviders()
                              .gradleProperty("kosabi.draft")
                              .map(Boolean::parseBoolean)
                              .orElse(false));
                  t.getAbiJar().set(project.getLayout().getBuildDirectory().file("kosabi/abi.jar"));
                  t.getAbiDir()
                      .set(project.getLayout().getBuildDirectory().dir("kosabi/abi-classes"));
                  t.getWorkDir().set(project.getLayout().getBuildDirectory().dir("kosabi/work"));
                });
    for (int k = 1; k <= MAX_LEVEL; k++) {
      TaskProvider<KosabiAbiTask> source = k < levels ? drafts.get(k - 1) : abiTask;
      final int lv = k;
      project
          .getConfigurations()
          .getByName("apiElements")
          .getOutgoing()
          .getVariants()
          .create(
              "kosabiLevel" + k,
              v -> {
                v.getAttributes()
                    .attribute(
                        LibraryElements.LIBRARY_ELEMENTS_ATTRIBUTE,
                        getObjects().named(LibraryElements.class, level(lv)));
                v.artifact(source.flatMap(KosabiAbiTask::getAbiJar), a -> a.setType("jar"));
              });
    }

    project
        .getConfigurations()
        .getByName("apiElements")
        .getOutgoing()
        .getVariants()
        .create(
            "kosabiAbi",
            v -> {
              v.getAttributes()
                  .attribute(
                      LibraryElements.LIBRARY_ELEMENTS_ATTRIBUTE,
                      getObjects().named(LibraryElements.class, KOSABI_ABI));
              // Compiles read a directory: a jar's entries are read under one lock per jar,
              // which dozens of parallel compiles in one Kotlin daemon contend on.
              if (Boolean.parseBoolean(System.getProperty("kosabi.abiJarArtifact", "false"))) {
                v.artifact(abiTask.flatMap(KosabiAbiTask::getAbiJar), a -> a.setType("jar"));
              } else {
                v.artifact(abiTask.flatMap(KosabiAbiTask::getAbiDir), a -> a.setType("directory"));
              }
            });
    project
        .getConfigurations()
        .getByName("apiElements")
        .getOutgoing()
        .getVariants()
        .create(
            "kosabiAbiJar",
            v -> {
              v.getAttributes()
                  .attribute(
                      LibraryElements.LIBRARY_ELEMENTS_ATTRIBUTE,
                      getObjects().named(LibraryElements.class, KOSABI_ABI_JAR));
              v.artifact(abiTask.flatMap(KosabiAbiTask::getAbiJar), a -> a.setType("jar"));
            });

    // kosabi.classAbi=true (verification builds only): the module's compile also writes its class
    // ABI with JetBrains' jvm-abi-gen, as Buck's abi_generation_mode = "class" does, and CompareABI
    // compares against that instead of the whole class jar.
    boolean classAbi =
        Boolean.parseBoolean(
            project.getProviders().gradleProperty("kosabi.classAbi").getOrElse("false"));
    org.gradle.api.provider.Provider<org.gradle.api.file.Directory> classAbiDir =
        project.getLayout().getBuildDirectory().dir("kosabi/class-abi");
    if (classAbi) {
      java.io.File abiGen = ext.getPluginDir().file("jvm-abi-gen.jar").get().getAsFile();
      String out = classAbiDir.get().getAsFile().getAbsolutePath();
      compileKotlin.configure(
          t -> {
            t.getCompilerOptions()
                .getFreeCompilerArgs()
                .addAll(
                    List.of(
                        "-Xplugin=" + abiGen.getAbsolutePath(),
                        "-P",
                        "plugin:org.jetbrains.kotlin.jvm.abi:outputDir=" + out,
                        // As Buck's kotlincd passes it: members in declaration order.
                        "-P",
                        "plugin:org.jetbrains.kotlin.jvm.abi:preserveDeclarationOrder=true"));
            t.getOutputs().dir(out);
          });
    }

    TaskProvider<Jar> jar = project.getTasks().named("jar", Jar.class);
    TaskProvider<KosabiCompareAbiTask> compare =
        project
            .getTasks()
            .register(
                "kosabiCompareAbi",
                KosabiCompareAbiTask.class,
                t -> {
                  t.setGroup("kosabi");
                  t.setDescription("Compares the Kosabi ABI with the ABI of the real classes.");
                  t.getSourceOnlyAbi().set(abiTask.flatMap(KosabiAbiTask::getAbiJar));
                  t.getClassJar().set(jar.flatMap(Jar::getArchiveFile));
                  if (classAbi) {
                    t.getClassAbiDir().set(classAbiDir);
                    if (hasJava) {
                      t.getJavaClassesDir()
                          .set(project.getLayout().getBuildDirectory().dir("classes/java/main"));
                    }
                  }
                  t.getCompareAbiJar().set(ext.getPluginDir().file("compareAbi.jar"));
                  t.getReport()
                      .set(project.getLayout().getBuildDirectory().file("kosabi/compare.txt"));
                  t.onlyIf(x -> t.getSourceOnlyAbi().get().getAsFile().isFile());
                });
    project.getTasks().named("check").configure(c -> c.dependsOn(compare));
  }

  /**
   * The module's mode from the root's kosabi-modes.properties
   * ("path=flat[:deps]|chained|header|class").
   */
  private static String moduleMode(Project project) {
    java.util.Properties modes = modesFile(project);
    if (modes == null) return "flat";
    // Properties treats ':' as a separator, so keys are written without the leading ':'.
    return modes.getProperty(project.getPath().substring(1), "flat").strip();
  }

  /** The root's kosabi-modes.properties, or null when there is none. */
  private static java.util.Properties modesFile(Project project) {
    File f =
        project
            .getRootProject()
            .file(
                project
                    .getProviders()
                    .gradleProperty("kosabi.modesFile")
                    .getOrElse("kosabi-modes.properties"));
    if (!f.isFile()) return null;
    java.util.Properties modes = new java.util.Properties();
    try (java.io.Reader r = java.nio.file.Files.newBufferedReader(f.toPath())) {
      modes.load(r);
    } catch (java.io.IOException e) {
      throw new java.io.UncheckedIOException(e);
    }
    return modes;
  }

  /**
   * Whether a sibling (project path with the leading ':', e.g. ":core") publishes a Kosabi ABI: it
   * has a modes-file entry with a mode other than "class". Siblings absent from the modes file
   * (e.g. multiplatform modules the Kosabi plugin never sees) and "class" siblings do not; flat
   * consumers keep their real class jars instead of stubbing them.
   */
  static boolean hasKosabiAbi(java.util.Properties modes, String projectPath) {
    if (modes == null) return false;
    String m = modes.getProperty(projectPath.substring(1));
    return m != null && !m.strip().equals("class");
  }

  private static void collectProjects(
      org.gradle.api.artifacts.result.ResolvedComponentResult component,
      Set<String> projects,
      Set<org.gradle.api.artifacts.component.ComponentIdentifier> seen) {
    if (!seen.add(component.getId())) return;
    if (component.getId() instanceof ProjectComponentIdentifier) {
      projects.add(((ProjectComponentIdentifier) component.getId()).getProjectPath());
    }
    for (org.gradle.api.artifacts.result.DependencyResult dep : component.getDependencies()) {
      if (dep instanceof org.gradle.api.artifacts.result.ResolvedDependencyResult) {
        collectProjects(
            ((org.gradle.api.artifacts.result.ResolvedDependencyResult) dep).getSelected(),
            projects,
            seen);
      }
    }
  }

  /**
   * The kotlin-compiler-embeddable version Kosabi's kotlinc runs use: -Pkosabi.compilerClasspath
   * when set (a KGP bootstrap or dev version has no published compiler), else the project's KGP
   * version.
   */
  static String compilerVersion(String kgpVersion, String override) {
    return override == null || override.isBlank() ? kgpVersion : override.strip();
  }

  /** The subset of the module's Java options that shapes its classes. */
  static List<String> javacArgs(JavaCompile t) {
    List<String> args = new ArrayList<>();
    CompileOptions o = t.getOptions();
    if (o.getRelease().isPresent()) {
      args.add("--release");
      args.add(o.getRelease().get().toString());
    } else {
      args.add("-source");
      args.add(t.getSourceCompatibility());
      args.add("-target");
      args.add(t.getTargetCompatibility());
    }
    if (o.getEncoding() != null) {
      args.add("-encoding");
      args.add(o.getEncoding());
    }
    args.addAll(o.getCompilerArgs());
    return args;
  }

  /** The subset of the module's Kotlin options that shapes its ABI. */
  static List<String> compilerArgs(KotlinJvmCompilerOptions o) {
    List<String> args = new ArrayList<>();
    args.add("-module-name");
    // Verbatim: the compiler sanitizes the META-INF/<module>.kotlin_module file name itself,
    // while metadata d2 records this name as is. (A sanitized name here changed d2 and the
    // classes regenerated from kept inline bodies away from stock.)
    args.add(o.getModuleName().get());
    if (o.getJvmTarget().isPresent()) {
      args.add("-jvm-target");
      args.add(o.getJvmTarget().get().getTarget());
    }
    if (o.getLanguageVersion().isPresent()) {
      args.add("-language-version");
      args.add(o.getLanguageVersion().get().getVersion());
    }
    if (o.getApiVersion().isPresent()) {
      args.add("-api-version");
      args.add(o.getApiVersion().get().getVersion());
    }
    if (o.getJvmDefault().isPresent()) {
      args.add("-jvm-default=" + o.getJvmDefault().get().getCompilerArgument());
    }
    for (String optIn : o.getOptIn().get()) {
      args.add("-opt-in=" + optIn);
    }
    if (o.getJavaParameters().getOrElse(false)) {
      args.add("-java-parameters");
    }
    args.addAll(o.getFreeCompilerArgs().get());
    return args;
  }

  static String path(Iterable<File> files) {
    StringBuilder sb = new StringBuilder();
    for (File f : files) {
      if (sb.length() > 0) sb.append(File.pathSeparatorChar);
      sb.append(f.getAbsolutePath());
    }
    return sb.toString();
  }
}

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

import org.gradle.api.DefaultTask;
import org.gradle.api.file.ConfigurableFileCollection;
import org.gradle.api.file.DirectoryProperty;
import org.gradle.api.file.RegularFileProperty;
import org.gradle.api.provider.ListProperty;
import org.gradle.api.provider.Property;
import org.gradle.api.tasks.CacheableTask;
import org.gradle.api.tasks.Classpath;
import org.gradle.api.tasks.IgnoreEmptyDirectories;
import org.gradle.api.tasks.Input;
import org.gradle.api.tasks.InputFile;
import org.gradle.api.tasks.InputFiles;
import org.gradle.api.tasks.Internal;
import org.gradle.api.tasks.OutputDirectory;
import org.gradle.api.tasks.OutputFile;
import org.gradle.api.tasks.PathSensitive;
import org.gradle.api.tasks.PathSensitivity;
import org.gradle.api.tasks.SkipWhenEmpty;
import org.gradle.api.tasks.TaskAction;
import org.gradle.workers.WorkerExecutor;

/** Kosabi phase C: stubsgen (kotlinc #1) then k2-jvm-abi-gen (kotlinc #2) to an ABI jar. */
@CacheableTask
public abstract class KosabiAbiTask extends DefaultTask {
  @InputFiles
  @SkipWhenEmpty
  @IgnoreEmptyDirectories
  @PathSensitive(PathSensitivity.RELATIVE)
  public abstract ConfigurableFileCollection getSources();

  /** Java sources of a mixed module: visible to both kotlinc runs, then compiled by javac. */
  @InputFiles
  @IgnoreEmptyDirectories
  @PathSensitive(PathSensitivity.RELATIVE)
  public abstract ConfigurableFileCollection getJavaSources();

  /** The ABI-shaping options of the module's compileJava. */
  @Input
  public abstract ListProperty<String> getJavacArgs();

  /** External jars (plus opted-in sibling Kosabi ABIs): never sibling-module classes. */
  @Classpath
  public abstract ConfigurableFileCollection getClasspath();

  @Classpath
  public abstract ConfigurableFileCollection getCompilerClasspath();

  @InputFiles
  @IgnoreEmptyDirectories
  @PathSensitive(PathSensitivity.RELATIVE)
  public abstract ConfigurableFileCollection getDepAliases();

  /** flatsi: the selected sibling sources that stand in for their ABIs (one path per line). */
  @org.gradle.api.tasks.InputFile
  @org.gradle.api.tasks.Optional
  @PathSensitive(PathSensitivity.NONE)
  public abstract org.gradle.api.file.RegularFileProperty getStandInList();

  @org.gradle.api.tasks.InputFiles
  @PathSensitive(PathSensitivity.ABSOLUTE)
  public abstract ConfigurableFileCollection getStandInFiles();

  @InputFile
  @PathSensitive(PathSensitivity.NONE)
  public abstract RegularFileProperty getStubsgenPlugin();

  @InputFile
  @PathSensitive(PathSensitivity.NONE)
  public abstract RegularFileProperty getAbiGenPlugin();

  @Input
  public abstract ListProperty<String> getCompilerArgs();

  @Input
  public abstract Property<String> getMode();

  /** Every sibling the module compiles against is on {@link #getClasspath()} as its ABI. */
  @Input
  public abstract Property<Boolean> getCompleteClasspath();

  /**
   * Java ABI of a mixed module: "javac" (full classes) or "stripped" (javac on body-stripped
   * copies).
   */
  @org.gradle.api.tasks.Input
  public abstract Property<String> getJavaAbi();

  /** Flat mode: the siblings' sources stand in for their ABIs (Kosabi standInSources). */
  @org.gradle.api.tasks.Input
  public abstract Property<Boolean> getStandIns();

  /**
   * Wave 1: a tolerant draft ABI (Kosabi draft=true; a failing javac leaves the Java classes out).
   */
  @org.gradle.api.tasks.Input
  public abstract Property<Boolean> getDraft();

  /** A draft that fails publishes this (the module's previous level) instead. */
  @org.gradle.api.tasks.InputFile
  @org.gradle.api.tasks.Optional
  @org.gradle.api.tasks.PathSensitive(org.gradle.api.tasks.PathSensitivity.NONE)
  public abstract RegularFileProperty getFallbackJar();

  /** "process" (default): reused worker JVMs. "classloader": inside the Gradle daemon. */
  @org.gradle.api.tasks.Internal
  public abstract Property<String> getIsolation();

  @OutputFile
  public abstract RegularFileProperty getAbiJar();

  /**
   * The ABI unpacked: consumers compile against a directory, which no compile shares a jar lock on.
   */
  @OutputDirectory
  public abstract DirectoryProperty getAbiDir();

  @Internal
  public abstract DirectoryProperty getWorkDir();

  @javax.inject.Inject
  protected abstract WorkerExecutor getWorkerExecutor();

  @TaskAction
  public void run() {
    // "daemon" (default): run in the Gradle daemon with a JVM-wide cached compiler classloader.
    // "process": the same, inside reused Gradle worker processes.
    org.gradle.workers.WorkQueue queue =
        getIsolation().get().equals("process") ? processQueue() : getWorkerExecutor().noIsolation();
    queue.submit(
        KosabiWorkAction.class,
        p -> {
          p.getSources().from(getSources());
          p.getJavaSources().from(getJavaSources());
          p.getJavacArgs().set(getJavacArgs());
          p.getJavaAbi().set(getJavaAbi());
          p.getStandIns().set(getStandIns());
          p.getDraft().set(getDraft());
          if (getFallbackJar().isPresent()) p.getFallbackJar().set(getFallbackJar());
          p.getClasspath().from(getClasspath());
          p.getStubsgenPlugin().set(getStubsgenPlugin());
          p.getAbiGenPlugin().set(getAbiGenPlugin());
          p.getCompilerArgs().set(getCompilerArgs());
          p.getMode().set(getMode());
          p.getCompleteClasspath().set(getCompleteClasspath());
          p.getCompilerClasspath().from(getCompilerClasspath());
          p.getDepAliases().from(getDepAliases());
          if (getStandInList().isPresent()) p.getStandInList().set(getStandInList());
          p.getAbiJar().set(getAbiJar());
          p.getAbiDir().set(getAbiDir());
          p.getWorkDir().set(getWorkDir());
        });
  }

  private org.gradle.workers.WorkQueue processQueue() {
    return getWorkerExecutor()
        // Worker processes are reused across tasks; each kotlinc run loads the plugin jars in a
        // fresh classloader, so in-daemon runs exhaust class space at high parallelism.
        .processIsolation(
            s -> {
              s.forkOptions(
                  f -> {
                    f.setMaxHeapSize("3g");
                    f.jvmArgs(
                        "-XX:CompressedClassSpaceSize=1g",
                        "-XX:+UseParallelGC",
                        "-Dkotlin.environment.keepalive=true");
                  });
            });
  }
}

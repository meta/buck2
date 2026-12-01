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

import java.io.ByteArrayOutputStream;
import java.io.IOException;
import java.io.UncheckedIOException;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import org.gradle.api.DefaultTask;
import org.gradle.api.file.RegularFileProperty;
import org.gradle.api.tasks.Classpath;
import org.gradle.api.tasks.InputFile;
import org.gradle.api.tasks.OutputFile;
import org.gradle.api.tasks.PathSensitive;
import org.gradle.api.tasks.PathSensitivity;
import org.gradle.api.tasks.TaskAction;
import org.gradle.process.ExecOperations;
import org.gradle.process.ExecResult;

/** Kosabi phase D: CompareABI verdict for this module (report only, never fails the build). */
public abstract class KosabiCompareAbiTask extends DefaultTask {
  @Classpath
  public abstract RegularFileProperty getSourceOnlyAbi();

  @Classpath
  public abstract RegularFileProperty getClassJar();

  @InputFile
  @PathSensitive(PathSensitivity.NONE)
  public abstract RegularFileProperty getCompareAbiJar();

  /** jvm-abi-gen's class ABI of the Kotlin classes (kosabi.classAbi); unset: the class jar. */
  @org.gradle.api.tasks.Optional
  @org.gradle.api.tasks.InputDirectory
  @PathSensitive(PathSensitivity.RELATIVE)
  public abstract org.gradle.api.file.DirectoryProperty getClassAbiDir();

  /** The Java classes of a mixed module, which jvm-abi-gen does not see; compared whole. */
  @org.gradle.api.tasks.Optional
  @org.gradle.api.tasks.InputDirectory
  @PathSensitive(PathSensitivity.RELATIVE)
  public abstract org.gradle.api.file.DirectoryProperty getJavaClassesDir();

  @OutputFile
  public abstract RegularFileProperty getReport();

  @javax.inject.Inject
  protected abstract ExecOperations getExec();

  @TaskAction
  public void run() {
    // Compare only what is ABI: class files and Kotlin module metadata. Gradle's jar also holds
    // directory entries, a manifest and resources, which a Kosabi ABI jar never contains.
    // Local and anonymous classes of non-inline bodies are not ABI (see NonAbiLocalClasses): the
    // class jar has them, a source-only ABI does not need them. Dropped from both sides.
    java.io.File tmp = getTemporaryDir();
    java.util.Set<String> nonAbi = NonAbiLocalClasses.of(classes(getClassJar().get().getAsFile()));
    java.util.Set<String> javaClasses = new java.util.HashSet<>();
    java.io.File javaDir = getJavaClassesDir().getAsFile().getOrNull();
    if (javaDir != null && javaDir.isDirectory()) {
      try (java.util.stream.Stream<java.nio.file.Path> s = Files.walk(javaDir.toPath())) {
        s.filter(f -> f.toString().endsWith(".class"))
            .forEach(
                f -> {
                  String r =
                      javaDir
                          .toPath()
                          .relativize(f)
                          .toString()
                          .replace(java.io.File.separatorChar, '/');
                  javaClasses.add(r.substring(0, r.length() - ".class".length()));
                });
      } catch (IOException e) {
        throw new UncheckedIOException(e);
      }
    }
    java.io.File abi =
        filter(
            getSourceOnlyAbi().get().getAsFile(),
            new java.io.File(tmp, "source-only-abi.jar"),
            nonAbi,
            javaClasses);
    java.io.File control =
        getClassAbiDir().isPresent()
            ? classAbiJar(
                getClassAbiDir().get().getAsFile(),
                getJavaClassesDir().getAsFile().getOrNull(),
                getClassJar().get().getAsFile(),
                new java.io.File(tmp, "jvm-abi-gen.jar"))
            : getClassJar().get().getAsFile();
    java.io.File cls = filter(control, new java.io.File(tmp, "class-abi.jar"), nonAbi, javaClasses);
    ByteArrayOutputStream out = new ByteArrayOutputStream();
    ExecResult r =
        getExec()
            .javaexec(
                s -> {
                  s.classpath(getCompareAbiJar());
                  s.getMainClass()
                      .set("com.facebook.kotlin.compilerplugins.testkit.compareAbi.CompareAbiMain");
                  s.args(abi.getAbsolutePath(), cls.getAbsolutePath());
                  s.setStandardOutput(out);
                  s.setErrorOutput(out);
                  s.setIgnoreExitValue(true);
                });
    String verdict =
        switch (r.getExitValue()) {
          case 0 -> "MATCH";
          case 1 -> "MISMATCH";
          default -> "TOOLING_ERROR";
        };
    try {
      Files.writeString(
          getReport().get().getAsFile().toPath(),
          "verdict="
              + verdict
              + "\nexit="
              + r.getExitValue()
              + "\n"
              + out.toString(StandardCharsets.UTF_8));
    } catch (IOException e) {
      throw new UncheckedIOException(e);
    }
  }

  /**
   * jvm-abi-gen's output plus the module's Java classes and the class jar's Kotlin module files:
   * the class ABI Buck compares a source-only ABI with.
   */
  private static java.io.File classAbiJar(
      java.io.File abiDir, java.io.File javaDir, java.io.File classJar, java.io.File out) {
    // Only the module's own classes: jvm-abi-gen can also write classes it did not compile
    // (seen with sibling ABIs from stand-in builds on the classpath).
    java.util.Set<String> own = new java.util.HashSet<>();
    try (java.util.zip.ZipFile z = new java.util.zip.ZipFile(classJar)) {
      for (java.util.zip.ZipEntry e : java.util.Collections.list(z.entries())) own.add(e.getName());
    } catch (IOException e) {
      throw new UncheckedIOException(e);
    }
    try (java.util.zip.ZipOutputStream zos =
        new java.util.zip.ZipOutputStream(Files.newOutputStream(out.toPath()))) {
      java.util.Set<String> seen = new java.util.HashSet<>();
      for (java.io.File root : java.util.Arrays.asList(abiDir, javaDir)) {
        if (root == null || !root.isDirectory()) continue;
        try (java.util.stream.Stream<java.nio.file.Path> s = Files.walk(root.toPath())) {
          for (java.nio.file.Path f : s.filter(Files::isRegularFile).sorted().toList()) {
            String name =
                root.toPath().relativize(f).toString().replace(java.io.File.separatorChar, '/');
            if (name.endsWith(".class") && !own.contains(name)) continue;
            if (!seen.add(name)) continue;
            zos.putNextEntry(new java.util.zip.ZipEntry(name));
            zos.write(Files.readAllBytes(f));
            zos.closeEntry();
          }
        }
      }
      try (java.util.zip.ZipFile z = new java.util.zip.ZipFile(classJar)) {
        for (java.util.zip.ZipEntry e : java.util.Collections.list(z.entries())) {
          String n = e.getName();
          if (n.startsWith("META-INF/") && n.endsWith(".kotlin_module") && seen.add(n)) {
            zos.putNextEntry(new java.util.zip.ZipEntry(n));
            z.getInputStream(e).transferTo(zos);
            zos.closeEntry();
          }
        }
      }
    } catch (IOException e) {
      throw new UncheckedIOException(e);
    }
    return out;
  }

  private static java.util.Map<String, byte[]> classes(java.io.File jar) {
    java.util.Map<String, byte[]> out = new java.util.HashMap<>();
    try (java.util.zip.ZipFile z = new java.util.zip.ZipFile(jar)) {
      for (java.util.zip.ZipEntry e : java.util.Collections.list(z.entries())) {
        if (e.getName().endsWith(".class")) {
          out.put(
              e.getName().substring(0, e.getName().length() - ".class".length()),
              z.getInputStream(e).readAllBytes());
        }
      }
    } catch (IOException e) {
      throw new UncheckedIOException(e);
    }
    return out;
  }

  private static java.io.File filter(
      java.io.File in, java.io.File out, java.util.Set<String> drop) {
    return filter(in, out, drop, java.util.Set.of());
  }

  /**
   * As above; the classes in {@code javaNames} (the module's Java classes) as {@link JavaAbiView}
   * sees them.
   */
  private static java.io.File filter(
      java.io.File in,
      java.io.File out,
      java.util.Set<String> drop,
      java.util.Set<String> javaNames) {
    try (java.util.zip.ZipFile z = new java.util.zip.ZipFile(in);
        java.util.zip.ZipOutputStream zos =
            new java.util.zip.ZipOutputStream(Files.newOutputStream(out.toPath()))) {
      java.util.List<? extends java.util.zip.ZipEntry> entries =
          java.util.Collections.list(z.entries());
      entries.sort(java.util.Comparator.comparing(java.util.zip.ZipEntry::getName));
      for (java.util.zip.ZipEntry e : entries) {
        String n = e.getName();
        if (e.isDirectory()
            || !(n.endsWith(".class")
                || (n.startsWith("META-INF/") && n.endsWith(".kotlin_module")))) continue;
        if (n.endsWith(".class") && drop.contains(n.substring(0, n.length() - ".class".length())))
          continue;
        zos.putNextEntry(new java.util.zip.ZipEntry(n));
        if (n.endsWith(".class")
            && javaNames.contains(n.substring(0, n.length() - ".class".length()))) {
          zos.write(JavaAbiView.of(z.getInputStream(e).readAllBytes()));
        } else {
          z.getInputStream(e).transferTo(zos);
        }
        zos.closeEntry();
      }
    } catch (IOException e) {
      throw new UncheckedIOException(e);
    }
    return out;
  }
}

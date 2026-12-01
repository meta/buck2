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

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertFalse;
import static org.junit.jupiter.api.Assertions.assertNotEquals;
import static org.junit.jupiter.api.Assertions.assertNotNull;
import static org.junit.jupiter.api.Assertions.assertTrue;

import java.nio.file.Files;
import java.nio.file.Path;
import java.util.List;
import java.util.Properties;
import java.util.concurrent.atomic.AtomicReference;
import org.gradle.api.Project;
import org.gradle.api.attributes.LibraryElements;
import org.gradle.testfixtures.ProjectBuilder;
import org.jetbrains.kotlin.gradle.dsl.KotlinJvmProjectExtension;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.io.TempDir;

class KosabiPluginTest {
  @TempDir Path tmpDir;

  /** A project with one Kotlin source, KGP and the Kosabi plugin; consume left unset when null. */
  private Project wireProject(Boolean consume) throws java.io.IOException {
    Path src = tmpDir.resolve("src/main/kotlin/foo");
    Files.createDirectories(src);
    Files.writeString(src.resolve("Foo.kt"), "package foo\nfun f(): Int = 1\n");
    Project p = ProjectBuilder.builder().withProjectDir(tmpDir.toFile()).build();
    p.getPluginManager().apply("org.jetbrains.kotlin.jvm");
    p.getPluginManager().apply(KosabiPlugin.class);
    if (consume != null) {
      p.getExtensions().getByType(KosabiExtension.class).getConsume().set(consume);
    }
    return p;
  }

  /** The compileClasspath's requested library elements, read during evaluation. */
  private static String requestedElements(Project p) {
    AtomicReference<String> requested = new AtomicReference<>();
    // Runs after KosabiPlugin's own afterEvaluate action (registration order).
    p.afterEvaluate(
        pr -> {
          LibraryElements e =
              pr.getConfigurations()
                  .getByName("compileClasspath")
                  .getAttributes()
                  .getAttribute(LibraryElements.LIBRARY_ELEMENTS_ATTRIBUTE);
          requested.set(e == null ? null : e.getName());
        });
    ((org.gradle.api.internal.project.ProjectInternal) p).evaluate();
    return requested.get();
  }

  @Test
  void compilerVersionFollowsKgpByDefault() {
    assertEquals("2.4.21", KosabiPlugin.compilerVersion("2.4.21", null));
    assertEquals("2.4.21", KosabiPlugin.compilerVersion("2.4.21", "  "));
  }

  @Test
  void compilerVersionOverrideWins() {
    assertEquals("2.4.21", KosabiPlugin.compilerVersion("2.5.20-dev", "2.4.21"));
    assertEquals("2.4.21", KosabiPlugin.compilerVersion("2.5.20-dev", " 2.4.21 "));
  }

  @Test
  void compilerArgsPassesModuleNameVerbatim() {
    // A moduleName with a colon (JetBrains: "org.jetbrains.kotlin:semantics.api"): the
    // compiler writes the .kotlin_module file name sanitized itself, while metadata d2
    // records the name verbatim. Sanitizing here would change the ABI's d2 (and the
    // classes regenerated from kept inline bodies) away from stock.
    Project p = ProjectBuilder.builder().build();
    p.getPluginManager().apply("org.jetbrains.kotlin.jvm");
    KotlinJvmProjectExtension kotlin = p.getExtensions().getByType(KotlinJvmProjectExtension.class);
    kotlin.getCompilerOptions().getModuleName().set("org.example:foo");
    List<String> args = KosabiPlugin.compilerArgs(kotlin.getCompilerOptions());
    int i = args.indexOf("-module-name");
    assertEquals("org.example:foo", args.get(i + 1));
  }

  @Test
  void siblingsWithoutModesEntryOrInClassModeHaveNoKosabiAbi() {
    // No modes file at all: no sibling has an ABI.
    assertFalse(KosabiPlugin.hasKosabiAbi(null, ":lib"));
    Properties modes = new Properties();
    // Absent from the modes file (e.g. a multiplatform module): no ABI.
    assertFalse(KosabiPlugin.hasKosabiAbi(modes, ":stdlib"));
    modes.setProperty("cls", "class");
    modes.setProperty("ws", "  class  ");
    assertFalse(KosabiPlugin.hasKosabiAbi(modes, ":cls"));
    assertFalse(KosabiPlugin.hasKosabiAbi(modes, ":ws"));
  }

  @Test
  void siblingsWithAnyOtherModeHaveAKosabiAbi() {
    Properties modes = new Properties();
    modes.setProperty("a", "flat");
    modes.setProperty("b", "flat:x,y");
    modes.setProperty("c", "flatsi");
    modes.setProperty("d", "standin");
    modes.setProperty("e", "chained");
    modes.setProperty("f", "wave");
    modes.setProperty("g", "wave3");
    modes.setProperty("h", "header");
    for (String m : new String[] {"a", "b", "c", "d", "e", "f", "g", "h"}) {
      assertTrue(KosabiPlugin.hasKosabiAbi(modes, ":" + m), m);
    }
  }

  @Test
  void consumeFalseLeavesCompileClasspathOffKosabiAbiButStillRegistersAbiTasks()
      throws java.io.IOException {
    Project p = wireProject(false);
    String requested = requestedElements(p);
    // Not wired to the ABI variant: the consumer resolves the real class jars.
    assertNotEquals(KosabiPlugin.KOSABI_ABI, requested);
    // The ABI tasks still run and publish.
    assertNotNull(p.getTasks().findByName("kosabiAbi"));
    assertNotNull(p.getTasks().findByName("kosabiAliases"));
  }

  @Test
  void consumeDefaultsToTrueAndWiresKosabiAbi() throws java.io.IOException {
    Project p = wireProject(null);
    assertEquals(KosabiPlugin.KOSABI_ABI, requestedElements(p));
    assertNotNull(p.getTasks().findByName("kosabiAbi"));
  }
}

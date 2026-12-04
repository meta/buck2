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

import com.facebook.infer.annotation.Nullsafe;
import com.google.common.io.Files;
import difflib.DiffUtils;
import difflib.Patch;
import java.io.IOException;
import java.nio.file.Path;
import java.util.Collections;
import java.util.List;

/**
 * Compares two jars.
 *
 * <p>By default the jars are compared byte for byte, and a difference is described as a unified
 * diff of their {@link JarDumper} dumps. In equivalence mode they are compared the way their
 * consumers see them, through {@link NormalizedJarDump}: jars that differ only in entry, member or
 * constant-pool order, in debug attributes or in the layout of Kotlin metadata's string table are
 * equivalent, and a difference is described as a unified diff of the normalized dumps, with Kotlin
 * metadata shown declaration by declaration.
 */
@Nullsafe(Nullsafe.Mode.LOCAL)
public final class JarDiffer {

  /** How two jars compare. */
  public enum Verdict {
    /** The jars are byte-identical. */
    IDENTICAL,
    /** The jars differ, but not in anything their consumers can see (equivalence mode only). */
    EQUIVALENT,
    /** The jars differ. */
    DIFFERENT,
  }

  /** A verdict and the diff that explains it, which is empty unless the verdict is DIFFERENT. */
  public static final class Result {
    public final Verdict verdict;
    public final List<String> diff;

    Result(Verdict verdict, List<String> diff) {
      this.verdict = verdict;
      this.diff = diff;
    }
  }

  private final Path left;
  private final Path right;
  private final JarDumper jarDumper = new JarDumper();
  private boolean equivalenceMode = false;

  public static List<String> diffJars(Path left, Path right) throws IOException {
    return new JarDiffer(left, right).diff();
  }

  public JarDiffer(Path left, Path right) {
    this.left = left;
    this.right = right;
  }

  public JarDiffer setAsmFlags(int asmFlags) {
    jarDumper.setAsmFlags(asmFlags);
    return this;
  }

  /**
   * Compares the jars the way their consumers see them; see {@link NormalizedJarDump}. The ASM
   * flags set with {@link #setAsmFlags} do not apply in this mode.
   */
  public JarDiffer setEquivalenceMode(boolean equivalenceMode) {
    this.equivalenceMode = equivalenceMode;
    return this;
  }

  public List<String> diff() throws IOException {
    return compare().diff;
  }

  public Result compare() throws IOException {
    if (Files.equal(left.toFile(), right.toFile())) {
      return new Result(Verdict.IDENTICAL, Collections.emptyList());
    }

    List<String> leftDump = equivalenceMode ? NormalizedJarDump.dump(left) : jarDumper.dump(left);
    List<String> rightDump =
        equivalenceMode ? NormalizedJarDump.dump(right) : jarDumper.dump(right);
    if (equivalenceMode && leftDump.equals(rightDump)) {
      return new Result(Verdict.EQUIVALENT, Collections.emptyList());
    }

    Patch<String> diff = DiffUtils.diff(leftDump, rightDump);
    return new Result(
        Verdict.DIFFERENT,
        DiffUtils.generateUnifiedDiff(left.toString(), right.toString(), leftDump, diff, 4));
  }
}

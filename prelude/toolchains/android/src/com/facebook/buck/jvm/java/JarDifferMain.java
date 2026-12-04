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

import java.io.IOException;
import java.io.PrintStream;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.ArrayList;
import java.util.List;

/** Command line for {@link JarDiffer}. */
public final class JarDifferMain {

  static final String USAGE =
      String.join(
          "\n",
          "usage: jar_differ [--exact] <left.jar> <right.jar>",
          "       jar_differ [--exact] --pairs <file>   (one `<label> <left.jar> <right.jar>` per"
              + " line)",
          "Compares in equivalence mode unless --exact is given, and prints each verdict and its"
              + " diff.",
          "--exact compares bytes: jars that differ only in zip metadata are DIFFERENT, with no"
              + " diff.",
          "Exit status: the worst verdict over all pairs, 0 identical, 1 equivalent, 2 different;",
          "3 for a usage error, an empty pairs file, or a pair that could not be compared.");

  private JarDifferMain() {}

  public static void main(String[] args) {
    int status;
    try {
      status = run(args, System.out, System.err);
    } catch (Throwable t) {
      // Such as OutOfMemoryError: the JVM's own status for an uncaught error is 1, which reads as
      // EQUIVALENT.
      t.printStackTrace();
      status = 3;
    }
    System.exit(status);
  }

  /** Runs the command line and returns its exit status. */
  public static int run(String[] args, PrintStream out, PrintStream err) {
    boolean exact = false;
    List<String> operands = new ArrayList<>();
    for (String arg : args) {
      if (arg.equals("--exact")) {
        exact = true;
      } else {
        operands.add(arg);
      }
    }
    List<String[]> pairs = new ArrayList<>();
    try {
      if (operands.size() == 2 && !operands.get(0).equals("--pairs")) {
        pairs.add(new String[] {"", operands.get(0), operands.get(1)});
      } else if (operands.size() == 2) {
        for (String line : Files.readAllLines(Path.of(operands.get(1)))) {
          String[] fields = line.trim().split("\\s+");
          if (fields.length == 3) {
            pairs.add(fields);
          } else if (!line.isBlank()) {
            err.println("not `<label> <left.jar> <right.jar>`: " + line);
            return 3;
          }
        }
      } else {
        err.println(USAGE);
        return 3;
      }
    } catch (IOException e) {
      err.println(e);
      return 3;
    }
    if (pairs.isEmpty()) {
      err.println("no pairs to compare");
      return 3;
    }

    JarDiffer.Verdict worst = JarDiffer.Verdict.IDENTICAL;
    boolean failed = false;
    for (String[] pair : pairs) {
      JarDiffer.Result result;
      try {
        result =
            new JarDiffer(Path.of(pair[1]), Path.of(pair[2])).setEquivalenceMode(!exact).compare();
      } catch (IOException | RuntimeException e) {
        err.println(pair[0] + ": cannot compare " + pair[1] + " and " + pair[2] + ": " + e);
        out.println(pair[0].isEmpty() ? "ERROR" : pair[0] + "\tERROR");
        failed = true;
        continue;
      }
      out.println(pair[0].isEmpty() ? result.verdict : pair[0] + "\t" + result.verdict);
      result.diff.forEach(out::println);
      if (result.verdict.compareTo(worst) > 0) {
        worst = result.verdict;
      }
    }
    return failed ? 3 : worst.ordinal();
  }
}

/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

package com.facebook.buck.android.dex;

import com.android.tools.r8.CompilationFailedException;
import com.android.tools.r8.CompilationMode;
import com.android.tools.r8.L8;
import com.android.tools.r8.L8Command;
import com.android.tools.r8.OutputMode;
import com.facebook.infer.annotation.Nullsafe;
import com.google.common.collect.ImmutableList;
import java.io.IOException;
import java.nio.file.Files;
import java.nio.file.Path;
import java.nio.file.Paths;
import java.util.ArrayList;
import java.util.List;
import java.util.Objects;
import java.util.regex.Matcher;
import java.util.regex.Pattern;
import java.util.stream.Stream;
import org.jetbrains.annotations.Nullable;
import org.kohsuke.args4j.CmdLineException;
import org.kohsuke.args4j.CmdLineParser;
import org.kohsuke.args4j.Option;

/**
 * Compiles the desugared library of core library desugaring to dex, for the classes that D8 rewrote
 * `java.*` API calls to, and adds it after the secondary dexes of the base APK. D8 cannot merge it
 * with other classes, so it is always in dex files of its own.
 */
@Nullsafe(Nullsafe.Mode.LOCAL)
public class L8ExecutableMain {
  private static final Pattern DEX_NAME = Pattern.compile("classes(\\d*)\\.dex");

  @Option(name = "--desugared-lib", required = true)
  private List<String> desugaredLibraryJars = new ArrayList<>();

  @Option(name = "--android-jar", required = true)
  private String androidJar;

  @Option(name = "--min-sdk-version")
  @Nullable
  private String minSdkVersionString = null;

  /** A directory of raw secondary dexes of the base APK, as `classes<N>.dex`. */
  @Option(name = "--secondary-dex-dir")
  private List<String> secondaryDexDirs = new ArrayList<>();

  /** Gets the files of the secondary dex directories and the dexes of the desugared library. */
  @Option(name = "--output-dir", required = true)
  private String outputDir;

  public static void main(String[] args) throws IOException, CompilationFailedException {
    L8ExecutableMain main = new L8ExecutableMain();
    CmdLineParser parser = new CmdLineParser(main);
    try {
      parser.parseArgument(args);
      main.run();
      System.exit(0);
    } catch (CmdLineException e) {
      System.err.println(e.toString());
      parser.printUsage(System.err);
      System.exit(1);
    }
  }

  private void run() throws IOException, CompilationFailedException {
    Path output = Paths.get(outputDir);
    Files.createDirectories(output);
    // The primary dex, `classes.dex`, is not among the secondary dexes.
    int lastDexNumber = 1;
    for (String dir : secondaryDexDirs) {
      Path secondaryDexDir = Paths.get(dir);
      try (Stream<Path> files = Files.walk(secondaryDexDir)) {
        for (Path file : (Iterable<Path>) files.filter(Files::isRegularFile)::iterator) {
          Path relative = secondaryDexDir.relativize(file);
          Path copy = output.resolve(relative);
          Files.createDirectories(Objects.requireNonNull(copy.getParent()));
          Files.copy(file, copy);
          lastDexNumber = Math.max(lastDexNumber, dexNumber(relative.toString()));
        }
      }
    }

    String scratchPath = System.getenv("BUCK_SCRATCH_PATH");
    Path l8Output =
        scratchPath == null || scratchPath.isEmpty()
            ? Files.createTempDirectory("l8")
            : Files.createTempDirectory(Paths.get(scratchPath), "l8");
    ImmutableList<Path> jars =
        desugaredLibraryJars.stream().map(Paths::get).collect(ImmutableList.toImmutableList());
    L8Command.Builder builder =
        Objects.requireNonNull(L8Command.builder(new D8Utils.D8DiagnosticsHandler()));
    builder.addProgramFiles(jars);
    builder.addLibraryFiles(Paths.get(androidJar));
    builder.addDesugaredLibraryConfiguration(DesugaredLibrary.readConfiguration(jars).get());
    builder.setMode(CompilationMode.RELEASE);
    builder.setOutput(l8Output, OutputMode.DexIndexed);
    if (minSdkVersionString != null) {
      builder.setMinApiLevel(Integer.parseInt(minSdkVersionString));
    }
    L8.run(builder.build());

    // L8 writes `classes.dex`, `classes2.dex` and so on.
    for (int i = 1; Files.exists(l8Output.resolve(dexName(i))); i++) {
      lastDexNumber++;
      Files.move(l8Output.resolve(dexName(i)), output.resolve(dexName(lastDexNumber)));
    }
  }

  /** The number of a `classes<N>.dex` at the root of a secondary dex directory, or 0. */
  private static int dexNumber(String relativePath) {
    Matcher matcher = DEX_NAME.matcher(relativePath);
    if (!matcher.matches()) {
      return 0;
    }
    @Nullable String number = matcher.group(1);
    return number == null || number.isEmpty() ? 1 : Integer.parseInt(number);
  }

  private static String dexName(int number) {
    return number == 1 ? "classes.dex" : "classes" + number + ".dex";
  }
}

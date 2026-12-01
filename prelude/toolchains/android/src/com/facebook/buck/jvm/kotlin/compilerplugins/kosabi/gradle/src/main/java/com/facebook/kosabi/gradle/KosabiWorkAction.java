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

import java.io.BufferedOutputStream;
import java.io.ByteArrayOutputStream;
import java.io.File;
import java.io.IOException;
import java.io.OutputStream;
import java.io.PrintStream;
import java.io.UncheckedIOException;
import java.lang.reflect.Method;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.ArrayList;
import java.util.Comparator;
import java.util.List;
import java.util.Set;
import java.util.jar.JarEntry;
import java.util.jar.JarOutputStream;
import java.util.stream.Stream;
import java.util.zip.CRC32;
import java.util.zip.ZipEntry;
import org.gradle.api.GradleException;
import org.gradle.api.file.ConfigurableFileCollection;
import org.gradle.api.file.DirectoryProperty;
import org.gradle.api.file.RegularFileProperty;
import org.gradle.api.provider.ListProperty;
import org.gradle.api.provider.Property;
import org.gradle.workers.WorkAction;
import org.gradle.workers.WorkParameters;

/** Runs the two Kosabi kotlinc invocations in-process, in an isolated compiler classloader. */
public abstract class KosabiWorkAction implements WorkAction<KosabiWorkAction.Params> {
  public interface Params extends WorkParameters {
    ConfigurableFileCollection getSources();

    ConfigurableFileCollection getJavaSources();

    ListProperty<String> getJavacArgs();

    Property<String> getJavaAbi();

    Property<Boolean> getStandIns();

    Property<Boolean> getDraft();

    RegularFileProperty getFallbackJar();

    RegularFileProperty getStandInList();

    ConfigurableFileCollection getClasspath();

    RegularFileProperty getStubsgenPlugin();

    RegularFileProperty getAbiGenPlugin();

    ListProperty<String> getCompilerArgs();

    Property<String> getMode();

    Property<Boolean> getCompleteClasspath();

    ConfigurableFileCollection getCompilerClasspath();

    /** Sibling typealias summaries (KosabiAliasesTask outputs); flat mode only. */
    ConfigurableFileCollection getDepAliases();

    RegularFileProperty getAbiJar();

    DirectoryProperty getAbiDir();

    DirectoryProperty getWorkDir();
  }

  private static final String STUBSGEN =
      "plugin:com.facebook.kotlin.compilerplugins.kosabi.stubsgen_k2";
  private static final String ABI_GEN = "plugin:com.facebook.k2.jvm.abi.gen";
  private static final long FIXED_TIME = 315532800000L; // 1980-01-01, reproducible jars

  @Override
  public void execute() {
    Params p = getParameters();
    try {
      run();
    } catch (RuntimeException e) {
      // A draft that still fails falls back to the module's previous level, so the next level and
      // the real ABI can go on; the real ABI is checked by CompareABI and byte identity anyway.
      if (!p.getDraft().getOrElse(false) || !p.getFallbackJar().isPresent()) throw e;
      Path fallback = p.getFallbackJar().get().getAsFile().toPath();
      Path jarOut = p.getAbiJar().get().getAsFile().toPath();
      Path dirOut = p.getAbiDir().get().getAsFile().toPath();
      try {
        Files.createDirectories(jarOut.getParent());
        Files.copy(fallback, jarOut, java.nio.file.StandardCopyOption.REPLACE_EXISTING);
        deleteRecursively(dirOut);
        Files.createDirectories(dirOut);
        try (java.util.zip.ZipFile z = new java.util.zip.ZipFile(fallback.toFile())) {
          for (java.util.zip.ZipEntry en : java.util.Collections.list(z.entries())) {
            if (en.isDirectory()) continue;
            Path t = dirOut.resolve(en.getName());
            Files.createDirectories(t.getParent());
            try (java.io.InputStream in = z.getInputStream(en)) {
              Files.copy(in, t);
            }
          }
        }
        write(
            p.getWorkDir().get().getAsFile().toPath().resolve("fallback.txt"),
            String.valueOf(e.getMessage()));
      } catch (IOException io) {
        throw new UncheckedIOException(io);
      }
    }
  }

  private void run() {
    Params p = getParameters();
    Path work = p.getWorkDir().get().getAsFile().toPath();
    StringBuilder steps = new StringBuilder("start " + System.currentTimeMillis() + "\n");
    long[] last = {System.nanoTime()};
    java.util.function.Consumer<String> lap =
        label -> {
          long now = System.nanoTime();
          steps.append(label).append(' ').append((now - last[0]) / 1_000_000).append('\n');
          last[0] = now;
        };
    Path abiJarPath = p.getAbiJar().get().getAsFile().toPath();
    Path state = work.resolveSibling(work.getFileName() + ".key");
    Path reused = work.resolveSibling(work.getFileName() + ".reused");
    String key = ReuseKey.src(p, KosabiWorkAction.class);
    List<File> cpFiles = new ArrayList<>(p.getClasspath().getFiles());
    AbiReuse.Decision decision =
        "false".equals(System.getenv("KOSABI_REUSE"))
            ? new AbiReuse.Decision(false, "disabled")
            : AbiReuse.decide(state, abiJarPath, key, cpFiles, p);
    lap.accept("key");
    if (decision.reuse()) {
      // Nothing the ABI reads changed: the last ABI jar stands, and dependents stay up to date.
      AbiReuse.record(state, key, cpFiles);
      write(reused, decision.why());
      Path abiDir = p.getAbiDir().get().getAsFile().toPath();
      if (!Files.isDirectory(abiDir) || isEmpty(abiDir)) unjar(abiJarPath, abiDir);
      return;
    }
    deleteIfExists(state);
    write(reused.resolveSibling(work.getFileName() + ".rebuilt"), decision.why());
    deleteIfExists(reused);
    deleteRecursively(work);
    Path stubs = work.resolve("stubs");
    Path stubClasses = work.resolve("stub-classes");
    Path abi = work.resolve("abi");
    Path stubsJar = work.resolve("stubs.jar");
    mkdirs(stubs, stubClasses, abi, work.resolve("tmp"));

    // Flat: sibling classes reached through star imports get explicit imports (StarImports); the
    // rewritten copies stand in for the sources in both Kosabi passes.
    List<String> sources =
        p.getCompleteClasspath().get()
            ? new ArrayList<>(
                p.getSources().getFiles().stream().map(File::getAbsolutePath).toList())
            : StarImports.rewrite(
                p.getSources().getFiles(),
                p.getDepAliases().getFiles(),
                p.getClasspath().getFiles(),
                work.resolve("star-imports"));
    lap.accept("starimports");
    sources.addAll(
        DepAliases.write(
            p.getSources().getFiles(), p.getDepAliases().getFiles(), work.resolve("aliases")));
    String classpath = KosabiPlugin.path(p.getClasspath().getFiles());
    // Stand-in mode (flat only): every sibling's sources stand in for its ABI; no stubs.
    boolean standIns = p.getStandIns().get() && !p.getCompleteClasspath().get();
    // flatsi: stubs as in flat mode, plus a selected list of sibling sources as stand-ins.
    boolean selected = p.getStandInList().isPresent() && !p.getCompleteClasspath().get();
    List<String> standInJava = new ArrayList<>();
    List<String> standInKotlin = new ArrayList<>();
    Path standInList = work.resolve("stand-ins.txt");
    Path standInClasses = work.resolve("stand-in-classes");
    if (selected) {
      List<String> all = new ArrayList<>();
      for (File f : KosabiPlugin.lines(p.getStandInList().get().getAsFile()))
        all.add(f.getAbsolutePath());
      write(standInList, String.join("\n", all) + "\n");
      for (String f : all) (f.endsWith(".java") ? standInJava : standInKotlin).add(f);
      standIns = true;
    } else if (standIns) {
      List<String> all =
          StandIns.collect(
              p.getSources().getFiles(),
              p.getJavaSources().getFiles(),
              p.getDepAliases().getFiles());
      write(standInList, String.join("\n", all) + "\n");
      for (String f : all) if (f.endsWith(".java")) standInJava.add(f);
    }
    List<String> javaSources = new ArrayList<>();
    for (File f : p.getJavaSources().getFiles()) javaSources.add(f.getAbsolutePath());
    javaSources.sort(null);
    lap.accept("prepare");

    if ("header".equals(p.getMode().get())) {
      List<String> headerArgs = common(p, classpath);
      headerArgs.add("-Xheader-mode");
      headerArgs.add(
          "-Xheader-mode-type=" + System.getProperty("kosabi.headerModeType", "compilation"));
      headerArgs.add("-d");
      headerArgs.add(abi.toString());
      headerArgs.addAll(sources);
      compile("header", headerArgs, "\u0000never", work);
      jar(abi, p.getAbiJar().get().getAsFile().toPath());
      sync(abi, p.getAbiDir().get().getAsFile().toPath());
      return;
    }

    // With every sibling on the classpath as its ABI, nothing is missing for stubs to stand in
    // for: abi-gen reports any type it cannot resolve.
    boolean runStubsgen = !p.getCompleteClasspath().get() && (!standIns || selected);
    List<String> stubArgs = common(p, classpath);
    stubArgs.add("-Xplugin=" + p.getStubsgenPlugin().get().getAsFile().getAbsolutePath());
    stubArgs.add("-P");
    stubArgs.add(STUBSGEN + ":stubsgen-dir=" + stubs);
    stubArgs.add("-P");
    stubArgs.add(STUBSGEN + ":stubs-class-dir=" + stubClasses);
    stubArgs.add("-d");
    stubArgs.add(work.resolve("tmp").toString());
    stubArgs.addAll(sources);
    stubArgs.addAll(javaSources);
    // Stubsgen sees the selected stand-ins as sources: it stubs only what neither declares.
    stubArgs.addAll(standInKotlin);
    stubArgs.addAll(standInJava);
    if (runStubsgen) {
      compile("stubsgen", stubArgs, "We're done with Stubgen", work);
    }
    lap.accept("stubsgen");
    jar(stubClasses, stubsJar);
    lap.accept("stubsjar");

    List<String> abiArgs =
        common(
            p,
            classpath.isEmpty() ? stubsJar.toString() : classpath + File.pathSeparator + stubsJar);
    abiArgs.add("-Xplugin=" + p.getAbiGenPlugin().get().getAsFile().getAbsolutePath());
    abiArgs.add("-P");
    abiArgs.add(ABI_GEN + ":outputDir=" + abi);
    boolean draft = p.getDraft().getOrElse(false);
    if (draft && Boolean.parseBoolean(System.getProperty("kosabi.draftOption", "true"))) {
      abiArgs.add("-P");
      abiArgs.add(ABI_GEN + ":draft=true");
    }
    if (standIns) {
      abiArgs.add("-P");
      abiArgs.add(ABI_GEN + ":standInSources=" + standInList);
      // the -jvm-default mode the stand-ins' own modules compile with (kosabi.standInJvmDefault)
      String siMode = System.getProperty("kosabi.standInJvmDefault", "no-compatibility");
      if (!siMode.isEmpty()) {
        abiArgs.add("-P");
        abiArgs.add(ABI_GEN + ":standInJvmDefault=" + siMode);
      }
      // `<mode> <path prefix>` lines for stand-ins from modules in another mode
      String siModes = System.getProperty("kosabi.standInJvmDefaultPaths", "");
      if (!siModes.isEmpty()) {
        abiArgs.add("-P");
        abiArgs.add(ABI_GEN + ":standInJvmDefaultPaths=" + siModes);
      }
      // Lazy stand-ins emit only the classes something resolves; when javac then misses a Kotlin
      // stand-in class, the ABI is redone with every stand-in resolved (below).
      if (Boolean.parseBoolean(System.getProperty("kosabi.lazyStandIns", "true"))) {
        abiArgs.add("-P");
        abiArgs.add(ABI_GEN + ":lazyStandIns=true");
      }
      if (!javaSources.isEmpty()) {
        abiArgs.add("-P");
        abiArgs.add(ABI_GEN + ":standInClassesDir=" + standInClasses);
      }
    }
    abiArgs.add("-d");
    abiArgs.add(abi.toString());
    abiArgs.addAll(sources);
    abiArgs.addAll(javaSources);
    try (Stream<Path> s = Files.walk(stubs)) {
      s.filter(f -> f.toString().endsWith(".kt")).sorted().forEach(f -> abiArgs.add(f.toString()));
    } catch (IOException e) {
      throw new UncheckedIOException(e);
    }
    lap.accept("abiargs");
    compile("abigen", abiArgs, "We're done with ABI", work);
    lap.accept("abigen");
    if (!javaSources.isEmpty()) {
      String javaCp = classpath;
      if (standIns && Files.isDirectory(standInClasses)) {
        Path j = work.resolve("stand-in-classes.jar");
        jar(standInClasses, j);
        javaCp = javaCp.isEmpty() ? j.toString() : javaCp + File.pathSeparator + j;
      }
      Path javacStubs = stubsJar;
      if (selected && !standInJava.isEmpty()) {
        // flatsi: the selected Java stand-ins go on the source path; stubs of the classes they or
        // the Kotlin stand-ins declare would shadow them with a guessed shape.
        Set<String> declared = new java.util.HashSet<>(StandIns.javaTypes(standInJava));
        if (Files.isDirectory(standInClasses)) {
          try (Stream<Path> s = Files.walk(standInClasses)) {
            s.filter(f -> f.toString().endsWith(".class"))
                .forEach(
                    f -> {
                      String r =
                          standInClasses.relativize(f).toString().replace(File.separatorChar, '/');
                      declared.add(r.substring(0, r.length() - 6));
                    });
          } catch (IOException e) {
            throw new UncheckedIOException(e);
          }
        }
        javacStubs = work.resolve("stubs-for-javac.jar");
        filterJar(stubsJar, javacStubs, declared);
      }
      try {
        javac(p, abi, javaCp, javacStubs, javaSources, standInJava, work);
      } catch (RuntimeException e) {
        if (draft) {
          // A draft without the module's Java classes still serves most consumers; the ones that
          // need them fail their wave-2 ABI and fall back to the chain.
          steps.append("javac-draft-failed 1\n");
          lap.accept("javac");
          jar(abi, p.getAbiJar().get().getAsFile().toPath());
          move(abi, p.getAbiDir().get().getAsFile().toPath());
          write(work.resolve("steps.txt"), steps.toString());
          return;
        }
        int lazy = abiArgs.indexOf(ABI_GEN + ":lazyStandIns=true");
        if (!selected || lazy < 0) throw e;
        abiArgs.remove(lazy);
        abiArgs.remove(lazy - 1);
        deleteRecursively(abi);
        deleteRecursively(standInClasses);
        steps.append("javac-retry-eager 1\n");
        compile("abigen", abiArgs, "We're done with ABI", work);
        javaCp = classpath;
        if (Files.isDirectory(standInClasses)) {
          Path j = work.resolve("stand-in-classes.jar");
          jar(standInClasses, j);
          javaCp = javaCp.isEmpty() ? j.toString() : javaCp + File.pathSeparator + j;
          Set<String> declared = new java.util.HashSet<>(StandIns.javaTypes(standInJava));
          try (Stream<Path> st = Files.walk(standInClasses)) {
            st.filter(f -> f.toString().endsWith(".class"))
                .forEach(
                    f -> {
                      String r =
                          standInClasses.relativize(f).toString().replace(File.separatorChar, '/');
                      declared.add(r.substring(0, r.length() - 6));
                    });
          } catch (IOException io) {
            throw new UncheckedIOException(io);
          }
          javacStubs = work.resolve("stubs-for-javac.jar");
          filterJar(stubsJar, javacStubs, declared);
        }
        javac(p, abi, javaCp, javacStubs, javaSources, standInJava, work);
      }
    }
    lap.accept("javac");
    jar(abi, p.getAbiJar().get().getAsFile().toPath());
    lap.accept("abijar");
    // The directory consumers compile against: a rename of the fresh output, not a copy.
    move(abi, p.getAbiDir().get().getAsFile().toPath());
    lap.accept("abidir");
    steps.append("end ").append(System.currentTimeMillis()).append('\n');
    AbiReuse.record(state, key, cpFiles);
    lap.accept("record");
    write(work.resolve("steps.txt"), steps.toString());
  }

  /**
   * Compiles the Java sources of a mixed module against its Kotlin ABI, as compileJava compiles
   * them against the Kotlin classes. The full Java classes stand in for their ABI.
   */
  private static void javac(
      Params p,
      Path abi,
      String classpath,
      Path stubsJar,
      List<String> javaSources,
      List<String> standInJava,
      Path work) {
    long t0 = System.nanoTime();
    if ("stripped".equals(p.getJavaAbi().get())) {
      // javac on copies without code (JavaBodies): the same declarations, bridges and constants,
      // and no body to attribute.
      List<String> stripped = new ArrayList<>();
      int k = 0;
      int kept = 0;
      for (String f : javaSources) {
        try {
          String out = JavaBodies.strip(Files.readString(Path.of(f)));
          if (out == null) {
            stripped.add(f);
            kept++;
            continue;
          }
          Path dest =
              work.resolve("java-stripped").resolve("J" + k++).resolve(Path.of(f).getFileName());
          Files.createDirectories(dest.getParent());
          Files.writeString(dest, out);
          stripped.add(dest.toString());
        } catch (IOException e) {
          throw new UncheckedIOException(e);
        }
      }
      write(work.resolve("java-stripped.txt"), "stripped " + k + " kept " + kept);
      javaSources = stripped;
    }
    // Stand-ins: the siblings' Java sources, stripped, on the source path, so javac sees their
    // declarations (and writes the bridges the module's classes need) without compiling them.
    String sourcepath = null;
    if (!standInJava.isEmpty()) {
      Path root = work.resolve("java-stand-ins");
      java.util.regex.Pattern pkg =
          java.util.regex.Pattern.compile(
              "^\\s*package\\s+([\\w.]+)\\s*;", java.util.regex.Pattern.MULTILINE);
      for (String f : standInJava) {
        try {
          String text = Files.readString(Path.of(f));
          java.util.regex.Matcher m = pkg.matcher(text);
          Path dir = m.find() ? root.resolve(m.group(1).replace('.', '/')) : root;
          Files.createDirectories(dir);
          String out = JavaBodies.strip(text);
          Files.writeString(dir.resolve(Path.of(f).getFileName()), out != null ? out : text);
        } catch (IOException e) {
          throw new UncheckedIOException(e);
        }
      }
      sourcepath = root.toString();
    }
    javax.tools.JavaCompiler javac = javax.tools.ToolProvider.getSystemJavaCompiler();
    if (javac == null) {
      throw new GradleException("kosabi: no system Java compiler for the Java sources");
    }
    List<String> args = new ArrayList<>(List.of("-proc:none", "-implicit:none", "-nowarn"));
    if (sourcepath != null) {
      args.add("-sourcepath");
      args.add(sourcepath);
    }
    args.add("-d");
    args.add(abi.toString());
    args.add("-cp");
    args.add(
        abi
            + (classpath.isEmpty() ? "" : File.pathSeparator + classpath)
            + File.pathSeparator
            + stubsJar);
    args.addAll(p.getJavacArgs().get());
    args.addAll(javaSources);
    ByteArrayOutputStream bytes = new ByteArrayOutputStream();
    int code = javac.run(null, bytes, bytes, args.toArray(new String[0]));
    String log = bytes.toString(StandardCharsets.UTF_8);
    write(work.resolve("javac.log"), String.join("\n", args) + "\n---\n" + log);
    write(work.resolve("javac.ms"), Long.toString((System.nanoTime() - t0) / 1_000_000));
    if (code != 0) {
      String head = log.length() > 6000 ? log.substring(0, 6000) + "\n..." : log;
      throw new GradleException("kosabi javac failed (exit " + code + "):\n" + head);
    }
  }

  private static List<String> common(Params p, String classpath) {
    List<String> args = new ArrayList<>();
    args.add("-no-stdlib");
    args.add("-no-reflect");
    args.add("-Xsuppress-version-warnings");
    args.addAll(p.getCompilerArgs().get());
    if (!classpath.isEmpty()) {
      args.add("-cp");
      args.add(classpath);
    }
    return args;
  }

  private void compile(String step, List<String> args, String doneMarker, Path work) {
    long t0 = System.nanoTime();
    ClassLoader cl =
        CompilerLoaders.get(new ArrayList<>(getParameters().getCompilerClasspath().getFiles()));
    ByteArrayOutputStream bytes = new ByteArrayOutputStream();
    int code;
    try (PrintStream err = new PrintStream(bytes, true, StandardCharsets.UTF_8)) {
      Class<?> k2 = Class.forName("org.jetbrains.kotlin.cli.jvm.K2JVMCompiler", true, cl);
      Object compiler = k2.getDeclaredConstructor().newInstance();
      Method exec = k2.getMethod("exec", PrintStream.class, String[].class);
      Object exit = exec.invoke(compiler, err, (Object) args.toArray(new String[0]));
      code = (int) exit.getClass().getMethod("getCode").invoke(exit);
    } catch (ReflectiveOperationException e) {
      throw new GradleException("kosabi: cannot run kotlinc for " + step, e);
    }
    String log = bytes.toString(StandardCharsets.UTF_8);
    write(work.resolve(step + ".log"), String.join("\n", args) + "\n---\n" + log);
    write(work.resolve(step + ".ms"), Long.toString((System.nanoTime() - t0) / 1_000_000));
    boolean ok = code == 0 || (code == 2 && log.contains(doneMarker));
    if (!ok) {
      String head = log.length() > 6000 ? log.substring(0, 6000) + "\n..." : log;
      throw new GradleException("kosabi " + step + " failed (exit " + code + "):\n" + head);
    }
  }

  /** Writes a reproducible jar: sorted entries, fixed timestamps, no manifest. */
  static boolean isEmpty(Path dir) {
    try (java.util.stream.Stream<Path> s = Files.list(dir)) {
      return s.findAny().isEmpty();
    } catch (IOException e) {
      throw new UncheckedIOException(e);
    }
  }

  static void unjar(Path jar, Path to) {
    try (java.util.zip.ZipInputStream in =
        new java.util.zip.ZipInputStream(Files.newInputStream(jar))) {
      Files.createDirectories(to);
      for (java.util.zip.ZipEntry e; (e = in.getNextEntry()) != null; ) {
        Path dst = to.resolve(e.getName()).normalize();
        if (!dst.startsWith(to)) throw new IOException("entry outside the target: " + e.getName());
        if (e.isDirectory()) {
          Files.createDirectories(dst);
        } else {
          Files.createDirectories(dst.getParent());
          Files.copy(in, dst, java.nio.file.StandardCopyOption.REPLACE_EXISTING);
        }
      }
    } catch (IOException e) {
      throw new UncheckedIOException(e);
    }
  }

  static void sync(Path from, Path to) {
    try {
      if (Files.exists(to)) {
        try (java.util.stream.Stream<Path> s = Files.walk(to)) {
          for (Path f : s.sorted(java.util.Comparator.reverseOrder()).toList()) Files.delete(f);
        }
      }
      try (java.util.stream.Stream<Path> s = Files.walk(from)) {
        for (Path f : s.toList()) {
          Path dst = to.resolve(from.relativize(f).toString());
          if (Files.isDirectory(f)) Files.createDirectories(dst);
          else Files.copy(f, dst);
        }
      }
    } catch (java.io.IOException e) {
      throw new java.io.UncheckedIOException(e);
    }
  }

  /** Copies a jar without the classes (and their nested classes) named in {@code drop}. */
  static void filterJar(Path in, Path out, Set<String> drop) {
    try (java.util.zip.ZipFile z = new java.util.zip.ZipFile(in.toFile());
        java.util.zip.ZipOutputStream o =
            new java.util.zip.ZipOutputStream(Files.newOutputStream(out))) {
      for (java.util.zip.ZipEntry e : java.util.Collections.list(z.entries())) {
        String n = e.getName();
        if (n.endsWith(".class")) {
          String c = n.substring(0, n.length() - 6);
          int d = c.indexOf('$', c.lastIndexOf('/') + 1);
          if (drop.contains(c) || (d >= 0 && drop.contains(c.substring(0, d)))) continue;
        }
        o.putNextEntry(new java.util.zip.ZipEntry(n));
        z.getInputStream(e).transferTo(o);
        o.closeEntry();
      }
    } catch (IOException e) {
      throw new UncheckedIOException(e);
    }
  }

  /** Replaces {@code to} with {@code from} by renaming (both live under the module's build dir). */
  static void move(Path from, Path to) {
    try {
      if (Files.exists(to)) {
        try (java.util.stream.Stream<Path> s = Files.walk(to)) {
          for (Path f : s.sorted(java.util.Comparator.reverseOrder()).toList()) Files.delete(f);
        }
      }
      Files.createDirectories(to.getParent());
      Files.move(from, to, java.nio.file.StandardCopyOption.ATOMIC_MOVE);
    } catch (IOException e) {
      throw new UncheckedIOException(e);
    }
  }

  static void jar(Path dir, Path out) {
    try {
      Files.createDirectories(out.getParent());
      List<Path> files;
      try (Stream<Path> s = Files.walk(dir)) {
        files =
            s.filter(Files::isRegularFile)
                .sorted(Comparator.comparing(f -> dir.relativize(f).toString()))
                .toList();
      }
      // Stored, not deflated: faster to write here and to read for every dependent compile.
      try (OutputStream os = new BufferedOutputStream(Files.newOutputStream(out), 1 << 16);
          JarOutputStream jos = new JarOutputStream(os)) {
        for (Path f : files) {
          byte[] bytes = Files.readAllBytes(f);
          CRC32 crc = new CRC32();
          crc.update(bytes);
          JarEntry e = new JarEntry(dir.relativize(f).toString().replace(File.separatorChar, '/'));
          e.setTime(FIXED_TIME);
          e.setMethod(ZipEntry.STORED);
          e.setSize(bytes.length);
          e.setCompressedSize(bytes.length);
          e.setCrc(crc.getValue());
          jos.putNextEntry(e);
          jos.write(bytes);
          jos.closeEntry();
        }
      }
    } catch (IOException e) {
      throw new UncheckedIOException(e);
    }
  }

  private static void mkdirs(Path... dirs) {
    try {
      for (Path d : dirs) Files.createDirectories(d);
    } catch (IOException e) {
      throw new UncheckedIOException(e);
    }
  }

  private static void deleteIfExists(Path f) {
    try {
      Files.deleteIfExists(f);
    } catch (IOException e) {
      throw new UncheckedIOException(e);
    }
  }

  private static void write(Path f, String s) {
    try {
      Files.writeString(f, s);
    } catch (IOException e) {
      throw new UncheckedIOException(e);
    }
  }

  static void deleteRecursively(Path dir) {
    if (!Files.exists(dir)) return;
    try (Stream<Path> s = Files.walk(dir)) {
      for (Path f : s.sorted(Comparator.reverseOrder()).toList()) Files.delete(f);
    } catch (IOException e) {
      throw new UncheckedIOException(e);
    }
  }
}

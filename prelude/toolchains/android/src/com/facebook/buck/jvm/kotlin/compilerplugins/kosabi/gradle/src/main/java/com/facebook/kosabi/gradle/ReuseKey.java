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
import java.io.IOException;
import java.io.InputStream;
import java.io.UncheckedIOException;
import java.net.URISyntaxException;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.security.MessageDigest;
import java.util.ArrayList;
import java.util.HashSet;
import java.util.HexFormat;
import java.util.List;
import java.util.Map;
import java.util.Set;
import java.util.concurrent.ConcurrentHashMap;
import java.util.function.Function;
import java.util.stream.Stream;

/**
 * The inputs a Kosabi ABI depends on, apart from the classpath, as one hash. Gradle reruns the ABI
 * task when any input changes; when this key is unchanged, a source change was only in non-inline
 * function bodies (see {@link SignatureHash}).
 *
 * <p>Java sources and typealias summaries count by content, Kotlin sources by their signature hash,
 * and tool jars (the plugin, the compiler, the Kosabi plugins) by path, size and modification time.
 * File hashes are cached per path, size and modification time for the daemon's lifetime.
 */
final class ReuseKey {
  private ReuseKey() {}

  private record Stamp(String path, long size, long modified) {}

  private static final Map<Stamp, byte[]> CONTENT = new ConcurrentHashMap<>();
  private static final Map<Stamp, byte[]> SIGNATURE = new ConcurrentHashMap<>();

  private static final Map<Stamp, Set<String>> IDENTIFIERS = new ConcurrentHashMap<>();

  static String src(KosabiWorkAction.Params p, Class<?> plugin) {
    MessageDigest md = SignatureHash.sha256();
    add(md, "kosabi-reuse-v2");
    add(md, "mode=" + p.getMode().get());
    add(md, "complete=" + p.getCompleteClasspath().get());
    add(md, "args=" + String.join("\u0000", p.getCompilerArgs().get()));
    add(md, "javac=" + String.join("\u0000", p.getJavacArgs().get()));
    tool(md, pluginJar(plugin));
    tool(md, p.getStubsgenPlugin().get().getAsFile());
    tool(md, p.getAbiGenPlugin().get().getAsFile());
    for (File f : p.getCompilerClasspath().getFiles()) tool(md, f);
    add(md, "aliases");
    for (File f : sorted(p.getDepAliases().getFiles())) hashed(md, f, CONTENT, ReuseKey::content);
    add(md, "kotlin");
    for (File f : sorted(p.getSources().getFiles())) {
      hashed(md, f, SIGNATURE, path -> SignatureHash.of(path));
    }
    add(md, "java");
    for (File f : sorted(p.getJavaSources().getFiles())) hashed(md, f, CONTENT, ReuseKey::content);
    return HexFormat.of().formatHex(md.digest());
  }

  /** The content hash of one classpath entry, hex. */
  static String contentHash(File f) {
    MessageDigest md = SignatureHash.sha256();
    hashed(md, f, CONTENT, ReuseKey::content);
    return HexFormat.of().formatHex(md.digest());
  }

  /**
   * Every name the module's ABI can depend on: the identifiers of the Kotlin sources outside
   * stripped bodies, and of the Java sources.
   */
  static Set<String> identifiers(KosabiWorkAction.Params p) {
    Set<String> out = new HashSet<>();
    for (File f : p.getSources().getFiles()) out.addAll(identifiers(f, true));
    for (File f : p.getJavaSources().getFiles()) out.addAll(identifiers(f, false));
    return out;
  }

  private static Set<String> identifiers(File f, boolean kotlin) {
    Stamp stamp =
        new Stamp(f.getAbsolutePath() + (kotlin ? "" : "|java"), f.length(), f.lastModified());
    return IDENTIFIERS.computeIfAbsent(
        stamp,
        k -> {
          String text;
          try {
            text = Files.readString(f.toPath(), StandardCharsets.UTF_8);
          } catch (IOException e) {
            throw new UncheckedIOException(e);
          }
          List<String> tokens = SignatureHash.tokens(text);
          if (kotlin) tokens = SignatureHash.strip(tokens);
          Set<String> ids = new HashSet<>();
          for (String t : tokens) {
            String id = t.startsWith("@") ? t.substring(1) : t;
            if (id.startsWith("`") && id.endsWith("`") && id.length() > 2)
              id = id.substring(1, id.length() - 1);
            if (!id.isEmpty() && Character.isJavaIdentifierStart(id.charAt(0))) ids.add(id);
          }
          return ids;
        });
  }

  private static List<File> sorted(Iterable<File> files) {
    List<File> out = new ArrayList<>();
    files.forEach(out::add);
    out.sort(null);
    return out;
  }

  private static void add(MessageDigest md, String s) {
    md.update(s.getBytes(StandardCharsets.UTF_8));
    md.update((byte) 0);
  }

  private static void tool(MessageDigest md, File f) {
    add(md, f.getAbsolutePath() + "|" + f.length() + "|" + f.lastModified());
  }

  private static void hashed(
      MessageDigest md, File f, Map<Stamp, byte[]> cache, Function<Path, byte[]> hash) {
    add(md, f.getAbsolutePath());
    if (f.isDirectory()) {
      try (Stream<Path> s = Files.walk(f.toPath())) {
        for (Path c : s.filter(Files::isRegularFile).sorted().toList()) {
          hashed(md, c.toFile(), cache, hash);
        }
      } catch (IOException e) {
        throw new UncheckedIOException(e);
      }
      return;
    }
    if (!f.exists()) {
      add(md, "missing");
      return;
    }
    Stamp stamp = new Stamp(f.getAbsolutePath(), f.length(), f.lastModified());
    md.update(cache.computeIfAbsent(stamp, k -> hash.apply(f.toPath())));
  }

  private static byte[] content(Path f) {
    MessageDigest md = SignatureHash.sha256();
    byte[] buf = new byte[1 << 16];
    try (InputStream in = Files.newInputStream(f)) {
      for (int n; (n = in.read(buf)) > 0; ) md.update(buf, 0, n);
    } catch (IOException e) {
      throw new UncheckedIOException(e);
    }
    return md.digest();
  }

  private static File pluginJar(Class<?> plugin) {
    try {
      return new File(plugin.getProtectionDomain().getCodeSource().getLocation().toURI());
    } catch (URISyntaxException | RuntimeException e) {
      return new File("unknown-plugin-location");
    }
  }
}

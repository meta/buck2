/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

package com.facebook.kosabi.gradle

import java.io.File
import java.io.IOException
import java.io.UncheckedIOException
import java.net.URISyntaxException
import java.nio.charset.StandardCharsets
import java.nio.file.Files
import java.nio.file.Path
import java.security.MessageDigest
import java.util.HexFormat
import java.util.concurrent.ConcurrentHashMap
import java.util.function.Function

/**
 * The inputs a Kosabi ABI depends on, apart from the classpath, as one hash. Gradle reruns the ABI
 * task when any input changes; when this key is unchanged, a source change was only in non-inline
 * function bodies (see [SignatureHash]).
 *
 * Java sources and typealias summaries count by content, Kotlin sources by their signature hash,
 * and tool jars (the plugin, the compiler, the Kosabi plugins) by path, size and modification time.
 * File hashes are cached per path, size and modification time for the daemon's lifetime.
 */
internal object ReuseKey {
  private data class Stamp(val path: String, val size: Long, val modified: Long)

  private val CONTENT = ConcurrentHashMap<Stamp, ByteArray>()
  private val SIGNATURE = ConcurrentHashMap<Stamp, ByteArray>()
  private val IDENTIFIERS = ConcurrentHashMap<Stamp, Set<String>>()

  fun src(
      p: KosabiWorkAction.Params,
      plugin: Class<*>,
      precomputedUnreadable: List<String>? = null,
  ): String {
    val md = SignatureHash.sha256()
    add(md, "kosabi-reuse-v2")
    add(md, "mode=" + p.mode.get())
    add(md, "complete=" + p.completeClasspath.get())
    add(
        md,
        "compileSubstitutions=" +
            p.compileSubstitutions.getOrElse(emptyList()).sorted().joinToString(","),
    )
    add(md, "fragments=" + p.fragmentSources.getOrElse(emptyList()).joinToString("\u0000"))
    add(md, "defaultFragment=" + p.defaultFragment.getOrElse(""))
    add(md, "headerModeType=" + p.headerModeType.getOrElse(""))
    add(md, "draftOption=" + p.draftOption.getOrElse(""))
    add(md, "inProcessStubsgen=" + p.inProcessStubsgen.getOrElse(""))
    add(md, "standInJvmDefault=" + p.standInJvmDefault.getOrElse(""))
    add(md, "standInJvmDefaultPaths=" + p.standInJvmDefaultPaths.getOrElse(""))
    if (p.standInJvmDefaultPathsFile.isPresent) {
      hashed(md, p.standInJvmDefaultPathsFile.get().asFile, CONTENT) { path -> content(path) }
    } else {
      add(md, "no-standInJvmDefaultPaths-file")
    }
    add(md, "lazyStandIns=" + p.lazyStandIns.getOrElse(""))
    add(md, "standInSelection=" + p.standInSelection.getOrElse(""))
    add(md, "skeletonStandIns=" + p.skeletonStandIns.getOrElse(false))
    add(md, "unknownReturnValueStatus=" + p.unknownReturnValueStatus.getOrElse(""))
    add(md, "abiValidationMode=" + p.abiValidationMode.getOrElse(""))
    if (p.unreadableDeclarations.getOrElse(false) && !p.completeClasspath.get()) {
      // The entries abi-gen reads, which also depend on which files exist under the root.
      add(md, "unreadableDeclarations")
      val entries =
          precomputedUnreadable
              ?: KosabiWorkAction.unreadableEntries(p, KosabiWorkAction.readableStandInPaths(p))
      for (e in entries) add(md, e)
    }
    add(md, "args=" + p.compilerArgs.get().joinToString("\u0000"))
    add(md, "jdkHome=" + p.jdkHome.getOrElse(""))
    add(md, "jdkVersion=" + p.jdkVersion.getOrElse(""))
    add(md, "javac=" + p.javacArgs.get().joinToString("\u0000"))
    tool(md, pluginJar(plugin))
    tool(md, p.stubsgenPlugin.get().asFile)
    tool(md, p.abiGenPlugin.get().asFile)
    for (f in p.compilerClasspath.files) tool(md, f)
    add(md, "aliases")
    for (f in sorted(p.depAliases.files)) hashed(md, f, CONTENT) { path -> content(path) }
    val depSkeletons = p.depSkeletons.files.filter { it.isFile }
    if (depSkeletons.isNotEmpty()) {
      add(md, "skeletons")
      for (f in sorted(depSkeletons)) hashed(md, f, CONTENT) { path -> content(path) }
    }
    add(md, "kotlin")
    for (f in sorted(p.sources.files)) {
      hashed(md, f, SIGNATURE) { path -> SignatureHash.of(path) }
    }
    add(md, "java")
    for (f in sorted(p.javaSources.files)) hashed(md, f, CONTENT) { path -> content(path) }
    add(md, "declarations=" + p.declarationArgs.getOrElse(emptyList()).joinToString("\u0000"))
    add(md, "declarationJdkHome=" + p.declarationJdkHome.getOrElse(""))
    add(md, "declarationJdkVersion=" + p.declarationJdkVersion.getOrElse(""))
    for (f in sorted(p.declarationSources.files)) hashed(md, f, CONTENT) { path -> content(path) }
    for (f in p.declarationClasspath.files) hashed(md, f, CONTENT) { path -> content(path) }
    return HexFormat.of().formatHex(md.digest())
  }

  /** The content hash of one classpath entry, hex. */
  fun contentHash(f: File): String {
    val md = SignatureHash.sha256()
    hashed(md, f, CONTENT) { path -> content(path) }
    return HexFormat.of().formatHex(md.digest())
  }

  /**
   * Every name the module's ABI can depend on: the identifiers of the Kotlin sources outside
   * stripped bodies, and of the Java sources.
   */
  fun identifiers(p: KosabiWorkAction.Params): Set<String> {
    val out = HashSet<String>()
    for (f in p.sources.files) out.addAll(identifiers(f, true))
    for (f in p.javaSources.files) out.addAll(identifiers(f, false))
    return out
  }

  private fun identifiers(f: File, kotlin: Boolean): Set<String> {
    val stamp = Stamp(f.absolutePath + (if (kotlin) "" else "|java"), f.length(), f.lastModified())
    return IDENTIFIERS.computeIfAbsent(stamp) {
      val text: String
      try {
        text = Files.readString(f.toPath(), StandardCharsets.UTF_8)
      } catch (e: IOException) {
        throw UncheckedIOException(e)
      }
      var tokens = SignatureHash.tokens(text)
      if (kotlin) tokens = SignatureHash.strip(tokens)
      val ids = HashSet<String>()
      for (t in tokens) {
        var id = if (t.startsWith("@")) t.substring(1) else t
        if (id.startsWith("`") && id.endsWith("`") && id.length > 2)
            id = id.substring(1, id.length - 1)
        if (!id.isEmpty() && Character.isJavaIdentifierStart(id[0])) ids.add(id)
      }
      ids
    }
  }

  private fun sorted(files: Iterable<File>): List<File> {
    val out = ArrayList<File>()
    files.forEach(out::add)
    out.sort()
    return out
  }

  private fun add(md: MessageDigest, s: String) {
    md.update(s.toByteArray(StandardCharsets.UTF_8))
    md.update(0.toByte())
  }

  private fun tool(md: MessageDigest, f: File) {
    add(md, "${f.absolutePath}|${f.length()}|${f.lastModified()}")
  }

  private fun hashed(
      md: MessageDigest,
      f: File,
      cache: MutableMap<Stamp, ByteArray>,
      hash: Function<Path, ByteArray>,
  ) {
    add(md, f.absolutePath)
    if (f.isDirectory) {
      Files.walk(f.toPath()).use { s ->
        for (c in s.filter { p -> Files.isRegularFile(p) }.sorted().toList()) {
          hashed(md, c.toFile(), cache, hash)
        }
      }
      return
    }
    if (!f.exists()) {
      add(md, "missing")
      return
    }
    val stamp = Stamp(f.absolutePath, f.length(), f.lastModified())
    md.update(cache.computeIfAbsent(stamp) { _ -> hash.apply(f.toPath()) })
  }

  private fun content(f: Path): ByteArray {
    val md = SignatureHash.sha256()
    val buf = ByteArray(1 shl 16)
    Files.newInputStream(f).use { input ->
      while (true) {
        val n = input.read(buf)
        if (n <= 0) break
        md.update(buf, 0, n)
      }
    }
    return md.digest()
  }

  private fun pluginJar(plugin: Class<*>): File {
    try {
      return File(plugin.protectionDomain.codeSource.location.toURI())
    } catch (e: URISyntaxException) {
      return File("unknown-plugin-location")
    } catch (e: RuntimeException) {
      return File("unknown-plugin-location")
    }
  }
}

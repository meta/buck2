/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

package com.facebook.buck.jvm.java.abi;

import static org.junit.Assert.assertEquals;
import static org.junit.Assert.assertFalse;
import static org.junit.Assert.assertTrue;
import static org.junit.Assert.fail;

import java.io.ByteArrayInputStream;
import java.io.IOException;
import java.io.InputStream;
import java.nio.charset.StandardCharsets;
import java.nio.file.Path;
import java.nio.file.Paths;
import java.util.HashMap;
import java.util.List;
import java.util.Map;
import java.util.concurrent.atomic.AtomicInteger;
import org.junit.Test;
import org.objectweb.asm.ClassVisitor;

public class AbiResourceFilterTest {

  @Test
  public void matchesSharedLibrariesAndSkipsOtherNamesWithoutOpeningStreams() throws IOException {
    NoStreamOpenLibraryReader reader = new NoStreamOpenLibraryReader();

    for (String path :
        List.of(
            "linux/x86_64/libfoo.so",
            "linux/libfoo.so.1.2.3",
            "win/amd64/foo.DLL",
            "darwin/libfoo.dylib",
            "darwin/libfoo.JNILIB",
            "META-INF/native/libnetty_tcnative_linux_x86_64.so",
            "python/module.pyd")) {
      assertTrue(path, AbiResourceFilter.isNativeBinaryResource(reader, Paths.get(path)));
    }

    for (String path :
        List.of(
            "META-INF/services/com.example.spi.So",
            "META-INF/services/com.example.spi.Dll",
            "META-INF/MANIFEST.MF",
            "META-INF/example.kotlin_module",
            "kotlin/kotlin.kotlin_builtins",
            "com/example/config.properties",
            "models/mesh.obj",
            "aix/ppc64/libsnappyjava.a",
            "pkg.so/metadata.txt",
            "libfoo.so.conf",
            "nativelibs/helper.aarch64_note",
            "com/example/Api.class")) {
      assertFalse(path, AbiResourceFilter.isNativeBinaryResource(reader, Paths.get(path)));
    }
  }

  @Test
  public void probesExtensionlessAndMultiArchNamesForElfHeader() throws IOException {
    InMemoryLibraryReader reader = new InMemoryLibraryReader();
    byte[] elf = new byte[] {0x7F, 'E', 'L', 'F', 2, 1, 1, 0};
    byte[] text = "plain text\n".getBytes(StandardCharsets.UTF_8);

    reader.put("servicerouter_libsidecar", elf);
    reader.put("alphajni_lib_so-extension", elf);
    reader.put("sidecar/clf_sidecar.x86_64", elf);
    reader.put("sidecar/clf_sidecar.aarch64", elf);
    reader.put("LICENSE", text);
    reader.put("short", new byte[] {0x7F, 'E'});

    assertTrue(
        AbiResourceFilter.isNativeBinaryResource(reader, Paths.get("servicerouter_libsidecar")));
    assertTrue(
        AbiResourceFilter.isNativeBinaryResource(reader, Paths.get("alphajni_lib_so-extension")));
    assertTrue(
        AbiResourceFilter.isNativeBinaryResource(reader, Paths.get("sidecar/clf_sidecar.x86_64")));
    assertTrue(
        AbiResourceFilter.isNativeBinaryResource(reader, Paths.get("sidecar/clf_sidecar.aarch64")));
    assertFalse(AbiResourceFilter.isNativeBinaryResource(reader, Paths.get("LICENSE")));
    assertFalse(AbiResourceFilter.isNativeBinaryResource(reader, Paths.get("short")));
    assertEquals(6, reader.openCount.get());
  }

  private static final class NoStreamOpenLibraryReader implements LibraryReader {
    @Override
    public List<Path> getRelativePaths() {
      return List.of();
    }

    @Override
    public InputStream openResourceFile(Path relativePath) {
      fail("openResourceFile should not be called for: " + relativePath);
      throw new AssertionError();
    }

    @Override
    public InputStream openInputStream(Path relativePath) {
      fail("openInputStream should not be called for: " + relativePath);
      throw new AssertionError();
    }

    @Override
    public void visitClass(Path relativePath, ClassVisitor cv, boolean skipCode) {
      throw new UnsupportedOperationException();
    }

    @Override
    public void close() {}
  }

  private static final class InMemoryLibraryReader implements LibraryReader {
    private final Map<String, byte[]> files = new HashMap<>();
    private final AtomicInteger openCount = new AtomicInteger();

    void put(String path, byte[] bytes) {
      files.put(path, bytes);
    }

    @Override
    public List<Path> getRelativePaths() {
      return List.of();
    }

    @Override
    public InputStream openResourceFile(Path relativePath) {
      openCount.incrementAndGet();
      return new ByteArrayInputStream(files.get(relativePath.toString().replace('\\', '/')));
    }

    @Override
    public InputStream openInputStream(Path relativePath) {
      return openResourceFile(relativePath);
    }

    @Override
    public void visitClass(Path relativePath, ClassVisitor cv, boolean skipCode) {
      throw new UnsupportedOperationException();
    }

    @Override
    public void close() {}
  }
}

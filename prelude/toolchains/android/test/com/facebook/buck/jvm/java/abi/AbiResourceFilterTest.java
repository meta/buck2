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

import com.facebook.buck.core.filesystems.AbsPath;
import java.io.ByteArrayInputStream;
import java.io.IOException;
import java.io.InputStream;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.nio.file.Paths;
import java.util.HashMap;
import java.util.List;
import java.util.Map;
import java.util.Set;
import java.util.concurrent.atomic.AtomicInteger;
import java.util.jar.Attributes;
import java.util.jar.JarEntry;
import java.util.jar.JarFile;
import java.util.jar.JarOutputStream;
import java.util.jar.Manifest;
import java.util.stream.Collectors;
import org.junit.Rule;
import org.junit.Test;
import org.junit.rules.TemporaryFolder;
import org.objectweb.asm.ClassVisitor;
import org.objectweb.asm.ClassWriter;
import org.objectweb.asm.Opcodes;

public class AbiResourceFilterTest {

  @Rule public TemporaryFolder temp = new TemporaryFolder();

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

  @Test
  public void stubJarDropsNativeBinariesAndPreservesServicesAndMetadataResources()
      throws IOException {
    Path inputJar = temp.newFile("input.jar").toPath();
    Manifest manifest = new Manifest();
    manifest.getMainAttributes().put(Attributes.Name.MANIFEST_VERSION, "1.0");
    manifest.getMainAttributes().putValue("Custom-Header", "kept");

    byte[] elfBytes = new byte[] {0x7F, 'E', 'L', 'F', 2, 1, 1, 0, 0, 0, 0, 0};

    try (JarOutputStream out = new JarOutputStream(Files.newOutputStream(inputJar), manifest)) {
      putEntry(out, "com/example/Api.class", minimalPublicClassBytes("com/example/Api"));
      // Native binaries that must be excluded from the ABI jar
      putEntry(out, "native_executable", elfBytes);
      putEntry(out, "jni_reader_so-extension", elfBytes);
      putEntry(out, "nativelibs/helper.aarch64", elfBytes);
      putEntry(out, "linux/x86_64/libzstd.so", elfBytes);
      putEntry(out, "META-INF/native/libnetty_tcnative_linux_x86_64.so", elfBytes);
      putEntry(out, "win/amd64/zstd.dll", new byte[] {'M', 'Z', 1, 2});
      putEntry(out, "darwin/aarch64/libzstd.dylib", new byte[] {1, 2, 3, 4});
      // Compile-time & non-native resources that must be preserved
      putEntry(
          out,
          "META-INF/example.kotlin_module",
          new byte[] {0, 0, 0, 1, 0, 0, 0, 0, 10, 3, 'f', 'o', 'o'});
      putEntry(
          out,
          "META-INF/services/com.example.spi.So",
          "com.example.spi.SoImpl\n".getBytes(StandardCharsets.UTF_8));
      putEntry(
          out,
          "META-INF/services/com.example.spi.Lib",
          "com.example.spi.LibImpl\n".getBytes(StandardCharsets.UTF_8));
      putEntry(
          out,
          "META-INF/services/com.example.spi.A",
          "com.example.spi.AImpl\n".getBytes(StandardCharsets.UTF_8));
      putEntry(
          out, "com/example/model/mesh.obj", "v 0.0 0.0 0.0\n".getBytes(StandardCharsets.UTF_8));
      putEntry(
          out, "com/example/config.properties", "timeout=30\n".getBytes(StandardCharsets.UTF_8));
    }

    AbsPath abiJar = AbsPath.of(temp.newFolder().toPath().resolve("output-abi.jar"));
    new StubJar(AbsPath.of(inputJar), false).writeTo(abiJar);

    try (JarFile result = new JarFile(abiJar.toFile())) {
      assertEquals("kept", result.getManifest().getMainAttributes().getValue("Custom-Header"));
      Set<String> fileEntries =
          result.stream()
              .filter(e -> !e.isDirectory())
              .map(JarEntry::getName)
              .collect(Collectors.toSet());
      assertEquals(
          Set.of(
              JarFile.MANIFEST_NAME,
              "com/example/Api.class",
              "META-INF/example.kotlin_module",
              "META-INF/services/com.example.spi.So",
              "META-INF/services/com.example.spi.Lib",
              "META-INF/services/com.example.spi.A",
              "com/example/model/mesh.obj",
              "com/example/config.properties"),
          fileEntries);

      Set<String> dirEntries =
          result.stream()
              .filter(JarEntry::isDirectory)
              .map(JarEntry::getName)
              .collect(Collectors.toSet());
      assertFalse(dirEntries.contains("linux/"));
      assertFalse(dirEntries.contains("nativelibs/"));
      assertFalse(dirEntries.contains("META-INF/native/"));
      assertFalse(dirEntries.contains("win/"));
      assertFalse(dirEntries.contains("darwin/"));
    }
  }

  private static void putEntry(JarOutputStream out, String name, byte[] bytes) throws IOException {
    out.putNextEntry(new JarEntry(name));
    out.write(bytes);
    out.closeEntry();
  }

  private static byte[] minimalPublicClassBytes(String internalName) {
    ClassWriter cw = new ClassWriter(0);
    cw.visit(
        Opcodes.V11,
        Opcodes.ACC_PUBLIC | Opcodes.ACC_SUPER,
        internalName,
        null,
        "java/lang/Object",
        null);
    var mv = cw.visitMethod(Opcodes.ACC_PUBLIC, "<init>", "()V", null, null);
    mv.visitCode();
    mv.visitVarInsn(Opcodes.ALOAD, 0);
    mv.visitMethodInsn(Opcodes.INVOKESPECIAL, "java/lang/Object", "<init>", "()V", false);
    mv.visitInsn(Opcodes.RETURN);
    mv.visitMaxs(1, 1);
    mv.visitEnd();
    cw.visitEnd();
    return cw.toByteArray();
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

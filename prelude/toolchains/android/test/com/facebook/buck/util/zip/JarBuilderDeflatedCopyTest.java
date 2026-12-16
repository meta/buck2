/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

package com.facebook.buck.util.zip;

import static org.junit.Assert.assertArrayEquals;
import static org.junit.Assert.assertEquals;
import static org.junit.Assert.assertNotEquals;
import static org.junit.Assert.assertNotNull;

import com.google.common.io.ByteStreams;
import java.io.ByteArrayOutputStream;
import java.io.IOException;
import java.io.InputStream;
import java.nio.ByteBuffer;
import java.nio.ByteOrder;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.HashMap;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;
import java.util.jar.JarFile;
import java.util.jar.JarOutputStream;
import java.util.zip.CRC32;
import java.util.zip.Deflater;
import java.util.zip.ZipEntry;
import java.util.zip.ZipFile;
import java.util.zip.ZipInputStream;
import org.junit.Rule;
import org.junit.Test;
import org.junit.rules.TemporaryFolder;

public class JarBuilderDeflatedCopyTest {

  private static final String TEXT_ENTRY = "com/example/text.txt";
  private static final String STORED_ENTRY = "com/example/stored.bin";
  private static final byte[] TEXT = compressibleText("the quick brown fox");
  private static final byte[] OTHER_TEXT = compressibleText("jumps over the lazy dog");
  private static final byte[] SHELL_PREFIX =
      "#!/bin/sh\nexec java -jar \"$0\" \"$@\"\n".getBytes(StandardCharsets.UTF_8);

  @Rule public TemporaryFolder temporaryFolder = new TemporaryFolder();

  @Test
  public void deflatedEntriesKeepTheirCompressedBytes() throws IOException {
    Path input = writeJar(Map.of(TEXT_ENTRY, TEXT));

    Path output = buildJar(input);

    assertEquals(compressedSize(input, TEXT_ENTRY), compressedSize(output, TEXT_ENTRY));
    assertEntryContent(output, TEXT_ENTRY, TEXT);
  }

  @Test
  public void signedJarEntriesAreDeflatedAgain() throws IOException {
    Path input = writeJar(Map.of(TEXT_ENTRY, TEXT, "META-INF/TEST.SF", TEXT));

    Path output = buildJar(input);

    assertNotEquals(compressedSize(input, TEXT_ENTRY), compressedSize(output, TEXT_ENTRY));
    assertEntryContent(output, TEXT_ENTRY, TEXT);
  }

  @Test
  public void hashedEntriesAreDeflatedAgain() throws IOException {
    Path input = writeJar(Map.of(TEXT_ENTRY, TEXT));

    Path output = buildJar(input, "--hash-entries");

    assertNotEquals(compressedSize(input, TEXT_ENTRY), compressedSize(output, TEXT_ENTRY));
    assertEntryContent(output, TEXT_ENTRY, TEXT);
    try (JarFile jar = new JarFile(output.toFile())) {
      assertNotNull(
          jar.getManifest()
              .getAttributes(TEXT_ENTRY)
              .getValue(CustomJarOutputStream.DIGEST_ATTRIBUTE_NAME));
    }
  }

  @Test
  public void storedEntriesStayStored() throws IOException {
    Path input = writeJar(Map.of(TEXT_ENTRY, TEXT));

    Path output = buildJar(input);

    try (ZipFile zip = new ZipFile(output.toFile())) {
      assertEquals(ZipEntry.STORED, zip.getEntry(STORED_ENTRY).getMethod());
    }
    assertEntryContent(output, STORED_ENTRY, TEXT);
  }

  @Test
  public void aNameStoredTwiceIsReadThroughJarFile() throws IOException {
    String first = "com/example/dupA.txt";
    String second = "com/example/dupB.txt";
    Map<String, byte[]> entries = new LinkedHashMap<>();
    entries.put(TEXT_ENTRY, TEXT);
    entries.put(first, TEXT);
    entries.put(second, TEXT);
    byte[] bytes = jarBytes(entries, "");
    assertEquals(2, replaceAll(bytes, utf8("dupB.txt"), utf8("dupA.txt")));
    Path input = write(bytes);

    Path output = buildJar(input);

    byte[] expected;
    long inputCompressedSize;
    try (ZipFile zip = new ZipFile(input.toFile())) {
      ZipEntry entry = zip.getEntry(first);
      inputCompressedSize = entry.getCompressedSize();
      try (InputStream in = zip.getInputStream(entry)) {
        expected = ByteStreams.toByteArray(in);
      }
    }
    assertEntryContent(output, first, expected);
    assertNotEquals(inputCompressedSize, compressedSize(output, first));
    assertEquals(compressedSize(input, TEXT_ENTRY), compressedSize(output, TEXT_ENTRY));
  }

  @Test
  public void aPrefixedArchiveIsReadThroughJarFile() throws IOException {
    Path jar = writeJar(Map.of(TEXT_ENTRY, TEXT));
    Path input = write(concat(SHELL_PREFIX, Files.readAllBytes(jar)));

    Path output = buildJar(input);

    assertNotEquals(compressedSize(jar, TEXT_ENTRY), compressedSize(output, TEXT_ENTRY));
    assertEntryContent(output, TEXT_ENTRY, TEXT);
  }

  @Test
  public void aPrefixedArchiveWithAdjustedOffsetsKeepsCompressedBytes() throws IOException {
    Path jar = writeJar(Map.of(TEXT_ENTRY, TEXT));
    Path input = write(prefixWithAdjustedOffsets(Files.readAllBytes(jar)));

    Path output = buildJar(input);

    assertEquals(compressedSize(jar, TEXT_ENTRY), compressedSize(output, TEXT_ENTRY));
    assertEntryContent(output, TEXT_ENTRY, TEXT);
  }

  @Test
  public void aPrefixedZip64ArchiveWithAdjustedOffsetsKeepsCompressedBytes() throws IOException {
    Map<String, byte[]> entries = new LinkedHashMap<>();
    entries.put(TEXT_ENTRY, TEXT);
    for (int i = 0; i < 0x10000; i++) {
      entries.put("com/example/many/" + i, new byte[] {(byte) i});
    }
    Path jar = write(jarBytes(entries, ""));
    Path input = write(prefixWithAdjustedOffsets(Files.readAllBytes(jar)));

    Path output = buildJar(input);

    assertEquals(compressedSize(jar, TEXT_ENTRY), compressedSize(output, TEXT_ENTRY));
    assertEntryContent(output, TEXT_ENTRY, TEXT);
    assertEntryContent(output, "com/example/many/65535", new byte[] {(byte) 65535});
  }

  @Test
  public void anEncryptedLocalHeaderIsReadThroughJarFile() throws IOException {
    byte[] bytes = jarBytes(Map.of(TEXT_ENTRY, TEXT), "");
    assertEquals(ZipEntry.LOCSIG, readInt(bytes, 0));
    bytes[ZipEntry.LOCFLG] |= 1;
    Path input = write(bytes);

    Path output = buildJar(input);

    assertNotEquals(compressedSize(input, TEXT_ENTRY), compressedSize(output, TEXT_ENTRY));
    assertEntryContent(output, TEXT_ENTRY, TEXT);
  }

  @Test
  public void anEndSignatureInTheCommentIsReadThroughJarFile() throws IOException {
    Path input = write(jarBytes(Map.of(TEXT_ENTRY, TEXT), "PK\u0005\u0006" + "A".repeat(18)));

    Path output = buildJar(input);

    assertNotEquals(compressedSize(input, TEXT_ENTRY), compressedSize(output, TEXT_ENTRY));
    assertEntryContent(output, TEXT_ENTRY, TEXT);
  }

  private Path buildJar(Path input, String... extraArgs) throws IOException {
    Path output = temporaryFolder.getRoot().toPath().resolve("output.jar");
    Path entriesToJar = temporaryFolder.newFile().toPath();
    Files.write(entriesToJar, List.of(input.toString()));
    String[] args =
        new String[] {"--output", output.toString(), "--entries-to-jar", entriesToJar.toString()};
    String[] allArgs = new String[args.length + extraArgs.length];
    System.arraycopy(args, 0, allArgs, 0, args.length);
    System.arraycopy(extraArgs, 0, allArgs, args.length, extraArgs.length);
    assertEquals(0, JarBuilderMain.run(allArgs));
    return output;
  }

  private Path writeJar(Map<String, byte[]> deflatedEntries) throws IOException {
    return write(jarBytes(deflatedEntries, ""));
  }

  private Path write(byte[] bytes) throws IOException {
    Path file = temporaryFolder.newFile().toPath();
    Files.write(file, bytes);
    return file;
  }

  /**
   * A jar with the given entries deflated at {@link Deflater#BEST_SPEED}, which merging at the
   * default level doesn't reproduce, plus {@link #STORED_ENTRY}.
   */
  private static byte[] jarBytes(Map<String, byte[]> deflatedEntries, String comment)
      throws IOException {
    ByteArrayOutputStream bytes = new ByteArrayOutputStream();
    try (JarOutputStream out = new JarOutputStream(bytes)) {
      out.setLevel(Deflater.BEST_SPEED);
      for (Map.Entry<String, byte[]> entry : deflatedEntries.entrySet()) {
        out.putNextEntry(new ZipEntry(entry.getKey()));
        out.write(entry.getValue());
        out.closeEntry();
      }
      ZipEntry stored = new ZipEntry(STORED_ENTRY);
      stored.setMethod(ZipEntry.STORED);
      stored.setSize(TEXT.length);
      stored.setCompressedSize(TEXT.length);
      CRC32 crc = new CRC32();
      crc.update(TEXT);
      stored.setCrc(crc.getValue());
      out.putNextEntry(stored);
      out.write(TEXT);
      out.closeEntry();
      out.setComment(comment);
    }
    return bytes.toByteArray();
  }

  private static long compressedSize(Path zip, String name) throws IOException {
    try (ZipFile zipFile = new ZipFile(zip.toFile())) {
      return zipFile.getEntry(name).getCompressedSize();
    }
  }

  /** Reads the entry through the central directory and again through the local headers. */
  private static void assertEntryContent(Path zip, String name, byte[] expected)
      throws IOException {
    try (ZipFile zipFile = new ZipFile(zip.toFile());
        InputStream in = zipFile.getInputStream(zipFile.getEntry(name))) {
      assertArrayEquals(expected, ByteStreams.toByteArray(in));
    }
    Map<String, byte[]> streamed = new HashMap<>();
    try (ZipInputStream in = new ZipInputStream(Files.newInputStream(zip))) {
      for (ZipEntry entry = in.getNextEntry(); entry != null; entry = in.getNextEntry()) {
        streamed.put(entry.getName(), ByteStreams.toByteArray(in));
      }
    }
    assertArrayEquals(expected, streamed.get(name));
  }

  /**
   * Puts {@link #SHELL_PREFIX} before a zip without a comment and moves every offset in its central
   * directory and end records by the prefix length, as {@code zip -A} does.
   */
  private static byte[] prefixWithAdjustedOffsets(byte[] zip) {
    int shift = SHELL_PREFIX.length;
    ByteBuffer buffer = ByteBuffer.wrap(zip).order(ByteOrder.LITTLE_ENDIAN);
    int end = zip.length - ZipEntry.ENDHDR;
    assertEquals(ZipEntry.ENDSIG, buffer.getInt(end));
    long centralDirectoryOffset = Integer.toUnsignedLong(buffer.getInt(end + ZipEntry.ENDOFF));
    int entryCount = Short.toUnsignedInt(buffer.getShort(end + ZipEntry.ENDTOT));
    int zip64Locator = end - 20;
    if (buffer.getInt(zip64Locator) == 0x07064b50) {
      int zip64End = (int) buffer.getLong(zip64Locator + 8);
      assertEquals(0x06064b50, buffer.getInt(zip64End));
      entryCount = (int) buffer.getLong(zip64End + 32);
      centralDirectoryOffset = buffer.getLong(zip64End + 48);
      buffer.putLong(zip64End + 48, centralDirectoryOffset + shift);
      buffer.putLong(zip64Locator + 8, zip64End + shift);
    }
    buffer.putInt(end + ZipEntry.ENDOFF, (int) centralDirectoryOffset + shift);
    int position = (int) centralDirectoryOffset;
    for (int i = 0; i < entryCount; i++) {
      assertEquals(ZipEntry.CENSIG, buffer.getInt(position));
      buffer.putInt(position + ZipEntry.CENOFF, buffer.getInt(position + ZipEntry.CENOFF) + shift);
      position +=
          ZipEntry.CENHDR
              + Short.toUnsignedInt(buffer.getShort(position + ZipEntry.CENNAM))
              + Short.toUnsignedInt(buffer.getShort(position + ZipEntry.CENEXT))
              + Short.toUnsignedInt(buffer.getShort(position + ZipEntry.CENCOM));
    }
    return concat(SHELL_PREFIX, zip);
  }

  private static int replaceAll(byte[] bytes, byte[] target, byte[] replacement) {
    int count = 0;
    for (int i = 0; i + target.length <= bytes.length; i++) {
      boolean match = true;
      for (int j = 0; j < target.length && match; j++) {
        match = bytes[i + j] == target[j];
      }
      if (match) {
        System.arraycopy(replacement, 0, bytes, i, replacement.length);
        count++;
      }
    }
    return count;
  }

  private static byte[] concat(byte[] first, byte[] second) {
    byte[] result = new byte[first.length + second.length];
    System.arraycopy(first, 0, result, 0, first.length);
    System.arraycopy(second, 0, result, first.length, second.length);
    return result;
  }

  private static int readInt(byte[] bytes, int offset) {
    return (bytes[offset] & 0xff)
        | (bytes[offset + 1] & 0xff) << 8
        | (bytes[offset + 2] & 0xff) << 16
        | (bytes[offset + 3] & 0xff) << 24;
  }

  private static byte[] utf8(String text) {
    return text.getBytes(StandardCharsets.UTF_8);
  }

  private static byte[] compressibleText(String words) {
    StringBuilder text = new StringBuilder();
    for (int i = 0; i < 20_000; i++) {
      text.append("line ").append(i * 7919 % 1000).append(": ").append(words).append('\n');
    }
    return utf8(text.toString());
  }
}

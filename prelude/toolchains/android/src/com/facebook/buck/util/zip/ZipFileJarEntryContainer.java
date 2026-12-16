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

import com.facebook.infer.annotation.Nullsafe;
import java.io.EOFException;
import java.io.File;
import java.io.IOException;
import java.io.OutputStream;
import java.nio.ByteBuffer;
import java.nio.ByteOrder;
import java.nio.channels.FileChannel;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.nio.file.StandardOpenOption;
import java.util.Arrays;
import java.util.HashMap;
import java.util.HashSet;
import java.util.List;
import java.util.Locale;
import java.util.Map;
import java.util.Set;
import java.util.jar.JarEntry;
import java.util.jar.JarFile;
import java.util.jar.Manifest;
import java.util.stream.Collectors;
import java.util.stream.Stream;
import java.util.zip.ZipEntry;
import org.jspecify.annotations.Nullable;

/** Provides all entries of a given zip or jar file, so they can be added to another jar. */
@Nullsafe(Nullsafe.Mode.LOCAL)
class ZipFileJarEntryContainer implements JarEntryContainer {

  private static final int ENCRYPTED_FLAG = 1;
  private static final int COPY_BUFFER_SIZE = 64 * 1024;

  private final Path jarFilePath;
  private final boolean readOnly;
  @Nullable private JarFile jar;
  @Nullable private FileChannel channel;

  public ZipFileJarEntryContainer(Path jarFilePath) {
    this(jarFilePath, false);
  }

  public ZipFileJarEntryContainer(Path jarFilePath, boolean readOnly) {
    this.jarFilePath = jarFilePath;
    this.readOnly = readOnly;
  }

  @Nullable
  @Override
  public Manifest getManifest() throws IOException {
    return getJarFile().getManifest();
  }

  /**
   * When deflated entries can be copied as they are, the {@link JarFile} is closed before this
   * returns, so a merge keeps one open file per input jar; it reopens for the entries that still
   * have to be read through it.
   */
  @Override
  public Stream<JarEntrySupplier> stream() throws IOException {
    JarFile jarFile = getJarFile();
    if (readOnly) {
      return jarFile.stream()
          .map(
              entry ->
                  new JarEntrySupplier(
                      makeCustomEntry(entry), true, () -> getJarFile().getInputStream(entry)));
    }
    List<JarEntry> entries = jarFile.stream().collect(Collectors.toList());
    Map<String, CentralDirectoryFileHeader> headers = readDeflatedCopyHeaders(jarFile.size());
    if (!headers.isEmpty()) {
      closeJarFile();
    }
    return entries.stream()
        .map(
            entry ->
                new JarEntrySupplier(
                    makeCustomEntry(entry),
                    false,
                    () -> getJarFile().getInputStream(entry),
                    deflatedDataReader(entry, headers.get(entry.getName()))));
  }

  @Override
  public void close() throws IOException {
    try {
      closeJarFile();
    } finally {
      if (channel != null) {
        channel.close();
        channel = null;
      }
    }
  }

  private JarFile getJarFile() throws IOException {
    if (jar == null) {
      try {
        File jarFile = jarFilePath.toFile();
        jar = new JarFile(jarFile);
      } catch (IOException e) {
        throw new IOException("Failed to process ZipFile " + jarFilePath, e);
      }
    }

    return jar;
  }

  private void closeJarFile() throws IOException {
    if (jar != null) {
      jar.close();
      jar = null;
    }
  }

  private FileChannel getChannel() throws IOException {
    if (channel == null) {
      channel = FileChannel.open(jarFilePath, StandardOpenOption.READ);
    }
    return channel;
  }

  /**
   * Central directory headers of the entries whose deflated bytes can be copied as they are, or
   * none when the central directory doesn't parse into exactly the {@code entryCount} entries
   * {@link JarFile} read. A signed jar gets none, so {@link JarFile} still verifies every entry it
   * reads; a name stored more than once is left out, as its bytes might not be the ones {@link
   * JarFile} would read.
   */
  private Map<String, CentralDirectoryFileHeader> readDeflatedCopyHeaders(int entryCount) {
    CentralDirectoryReader reader = new CentralDirectoryReader();
    List<CentralDirectoryFileHeader> files;
    try {
      CentralDirectoryHeader directory = reader.readCentralDirectory(jarFilePath, false);
      if (directory.getCount() != entryCount
          || directory.getOffset() < 0
          || directory.getSize() > Files.size(jarFilePath) - directory.getOffset()) {
        return Map.of();
      }
      files = reader.readCentralDirectory(jarFilePath).getFiles();
    } catch (IOException | RuntimeException e) {
      // A zip that JarFile opens but this reader can't parse is read through JarFile.
      return Map.of();
    }
    if (files.size() != entryCount) {
      return Map.of();
    }
    Map<String, CentralDirectoryFileHeader> headers = new HashMap<>();
    Set<String> duplicates = new HashSet<>();
    for (CentralDirectoryFileHeader header : files) {
      if (isSignatureFile(header.getName())) {
        return Map.of();
      }
      if (headers.put(header.getName(), header) != null) {
        duplicates.add(header.getName());
      }
    }
    headers.keySet().removeAll(duplicates);
    return headers;
  }

  private static boolean isSignatureFile(String name) {
    String upperCaseName = name.toUpperCase(Locale.ROOT);
    return upperCaseName.startsWith("META-INF/")
        && (upperCaseName.startsWith("META-INF/SIG-")
            || upperCaseName.endsWith(".SF")
            || upperCaseName.endsWith(".RSA")
            || upperCaseName.endsWith(".DSA")
            || upperCaseName.endsWith(".EC"));
  }

  private JarEntrySupplier.@Nullable DeflatedDataReader deflatedDataReader(
      ZipEntry entry, @Nullable CentralDirectoryFileHeader header) {
    if (header == null
        || entry.getMethod() != ZipEntry.DEFLATED
        || entry.getCrc() == -1
        || entry.getSize() < 0
        || entry.getSize() != header.getUncompressedSize()
        || entry.getCompressedSize() != header.getCompressedSize()
        || header.getCompressedSize() <= 0
        || header.getOffset() < 0) {
      return null;
    }
    return () -> openDeflatedData(entry.getName(), header);
  }

  /**
   * Locates the entry's deflated bytes after its local header, or returns null when the local
   * header doesn't describe this entry as a plain deflated one or the bytes would run past the end
   * of the file, which leaves the entry to {@link JarFile}.
   */
  private JarEntrySupplier.@Nullable DeflatedData openDeflatedData(
      String name, CentralDirectoryFileHeader header) throws IOException {
    FileChannel channel = getChannel();
    byte[] nameBytes = name.getBytes(StandardCharsets.UTF_8);
    long localHeaderOffset = header.getOffset();
    long compressedSize = header.getCompressedSize();
    ByteBuffer localHeader =
        ByteBuffer.allocate(ZipEntry.LOCHDR + nameBytes.length).order(ByteOrder.LITTLE_ENDIAN);
    if (!readFully(channel, localHeader, localHeaderOffset)
        || localHeader.getInt(0) != ZipEntry.LOCSIG
        || (localHeader.getShort(ZipEntry.LOCFLG) & ENCRYPTED_FLAG) != 0
        || localHeader.getShort(ZipEntry.LOCHOW) != ZipEntry.DEFLATED
        || Short.toUnsignedInt(localHeader.getShort(ZipEntry.LOCNAM)) != nameBytes.length
        || !Arrays.equals(
            localHeader.array(),
            ZipEntry.LOCHDR,
            localHeader.capacity(),
            nameBytes,
            0,
            nameBytes.length)) {
      return null;
    }
    long dataOffset =
        localHeaderOffset
            + ZipEntry.LOCHDR
            + nameBytes.length
            + Short.toUnsignedInt(localHeader.getShort(ZipEntry.LOCEXT));
    if (dataOffset > channel.size() - compressedSize) {
      return null;
    }
    return new JarEntrySupplier.DeflatedData() {
      @Override
      public long getCompressedSize() {
        return compressedSize;
      }

      @Override
      public void writeTo(OutputStream out) throws IOException {
        copy(dataOffset, compressedSize, out);
      }
    };
  }

  private void copy(long position, long size, OutputStream out) throws IOException {
    FileChannel channel = getChannel();
    ByteBuffer buffer = ByteBuffer.allocate((int) Math.min(size, COPY_BUFFER_SIZE));
    long end = position + size;
    while (position < end) {
      buffer.clear();
      buffer.limit((int) Math.min(buffer.capacity(), end - position));
      int read = channel.read(buffer, position);
      if (read < 0) {
        throw new EOFException("Unexpected end of " + jarFilePath + " at " + position);
      }
      out.write(buffer.array(), 0, read);
      position += read;
    }
  }

  private static boolean readFully(FileChannel channel, ByteBuffer buffer, long position)
      throws IOException {
    while (buffer.hasRemaining()) {
      if (channel.read(buffer, position + buffer.position()) < 0) {
        return false;
      }
    }
    return true;
  }

  private static CustomZipEntry makeCustomEntry(ZipEntry entry) {
    CustomZipEntry wrappedEntry = new CustomZipEntry(entry);

    // For deflated entries, the act of re-"putting" this entry means we're re-compressing
    // the data that we've just uncompressed.  Due to various environmental issues (e.g. a
    // newer version of zlib, changed compression settings), we may end up with a different
    // compressed size.  This causes an issue in java's `java.util.zip.ZipOutputStream`
    // implementation, as it only updates the compressed size field if one of `crc`,
    // `compressedSize`, or `size` is -1.  When we copy the entry as-is, none of these are
    // -1, and we may end up with an incorrect compressed size, in which case, we'll get an
    // exception.  So, for deflated entries, reset the compressed size to -1 (as the
    // ZipEntry(String) would).
    // See https://github.com/spearce/buck/commit/8338c1c3d4a546f577eed0c9941d9f1c2ba0a1b7.
    if (wrappedEntry.getMethod() == ZipEntry.DEFLATED) {
      wrappedEntry.setCompressedSize(-1);
    }

    return wrappedEntry;
  }
}

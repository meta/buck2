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

import com.facebook.buck.util.function.ThrowingSupplier;
import com.facebook.infer.annotation.Nullsafe;
import java.io.IOException;
import java.io.InputStream;
import java.io.OutputStream;
import java.util.Objects;
import org.jspecify.annotations.Nullable;

/**
 * Encapsulates a file or directory to be added as a single entry to a jar by {@link JarBuilder}.
 */
@Nullsafe(Nullsafe.Mode.LOCAL)
public class JarEntrySupplier {
  /** An entry's deflated bytes as its source zip stores them. */
  public interface DeflatedData {
    long getCompressedSize();

    void writeTo(OutputStream out) throws IOException;
  }

  /** Locates an entry's deflated bytes in its source zip. */
  public interface DeflatedDataReader {
    /**
     * @return the entry's deflated bytes, or null when they can't be copied as they are
     */
    @Nullable DeflatedData open() throws IOException;
  }

  private final CustomZipEntry entry;
  private final @Nullable ThrowingSupplier<InputStream, IOException> inputStreamSupplier;
  private final @Nullable DeflatedDataReader deflatedDataReader;
  private final boolean readOnly;

  public JarEntrySupplier(
      CustomZipEntry entry,
      @Nullable ThrowingSupplier<InputStream, IOException> inputStreamSupplier) {
    this(entry, false, inputStreamSupplier);
  }

  public JarEntrySupplier(
      CustomZipEntry entry,
      boolean readOnly,
      @Nullable ThrowingSupplier<InputStream, IOException> inputStreamSupplier) {
    this(entry, readOnly, inputStreamSupplier, null);
  }

  /**
   * @param deflatedDataReader reads the entry's deflated bytes, so a deflated entry can be copied
   *     without inflating and deflating it again. The entry must carry the source's CRC and size.
   */
  public JarEntrySupplier(
      CustomZipEntry entry,
      boolean readOnly,
      @Nullable ThrowingSupplier<InputStream, IOException> inputStreamSupplier,
      @Nullable DeflatedDataReader deflatedDataReader) {
    this.entry = entry;
    this.readOnly = readOnly;
    this.inputStreamSupplier = inputStreamSupplier;
    this.deflatedDataReader = deflatedDataReader;
  }

  /**
   * @return the entry's deflated bytes as its source stores them, or null when the entry has to be
   *     read through {@link #getInputStreamSupplier()}
   */
  public @Nullable DeflatedData openDeflatedData() throws IOException {
    return deflatedDataReader == null ? null : deflatedDataReader.open();
  }

  public CustomZipEntry getEntry() {
    return entry;
  }

  public ThrowingSupplier<InputStream, IOException> getInputStreamSupplier() {
    return Objects.requireNonNull(inputStreamSupplier);
  }

  public boolean isReadOnly() {
    return readOnly;
  }
}

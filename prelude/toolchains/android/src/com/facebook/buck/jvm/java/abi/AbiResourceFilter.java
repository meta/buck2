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

import com.facebook.infer.annotation.Nullsafe;
import com.google.common.io.ByteStreams;
import java.io.IOException;
import java.io.InputStream;
import java.nio.file.Path;
import java.util.Arrays;
import java.util.regex.Pattern;

/**
 * Identifies native binary resources (shared libraries and ELF executables) that compilers and
 * annotation processors do not read from ABI jars.
 */
@Nullsafe(Nullsafe.Mode.LOCAL)
final class AbiResourceFilter {

  private static final Pattern SHARED_LIBRARY =
      Pattern.compile(".*\\.(so(\\.\\d+)*|dll|dylib|jnilib|pyd)", Pattern.CASE_INSENSITIVE);

  /** Extensionless names and multi-arch suffixes, as used by packaged sidecar executables. */
  private static final Pattern EXECUTABLE_CANDIDATE =
      Pattern.compile("[^.]+|.+\\.(x86_64|aarch64)");

  private static final byte[] ELF_MAGIC = {0x7F, 'E', 'L', 'F'};

  private AbiResourceFilter() {}

  static boolean isNativeBinaryResource(LibraryReader input, Path relativePath) throws IOException {
    Path fileName = relativePath.getFileName();
    // Service provider files are named after interfaces, which may end in e.g. `.So`.
    if (fileName == null || relativePath.startsWith("META-INF/services")) {
      return false;
    }
    String name = fileName.toString();
    if (SHARED_LIBRARY.matcher(name).matches()) {
      return true;
    }
    return EXECUTABLE_CANDIDATE.matcher(name).matches() && isElf(input, relativePath);
  }

  private static boolean isElf(LibraryReader input, Path relativePath) throws IOException {
    byte[] header = new byte[ELF_MAGIC.length];
    try (InputStream stream = input.openResourceFile(relativePath)) {
      return ByteStreams.read(stream, header, 0, header.length) == header.length
          && Arrays.equals(header, ELF_MAGIC);
    }
  }
}

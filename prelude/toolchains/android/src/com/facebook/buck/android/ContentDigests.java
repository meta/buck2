/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

package com.facebook.buck.android;

import com.facebook.infer.annotation.Nullsafe;
import java.io.BufferedReader;
import java.io.File;
import java.io.FileInputStream;
import java.io.IOException;
import java.io.InputStream;
import java.io.InputStreamReader;
import java.io.RandomAccessFile;
import java.nio.ByteBuffer;
import java.nio.ByteOrder;
import java.nio.charset.StandardCharsets;
import java.security.MessageDigest;
import java.security.NoSuchAlgorithmException;
import java.util.Arrays;
import java.util.Collections;
import java.util.Objects;
import java.util.regex.Pattern;
import java.util.zip.ZipEntry;
import java.util.zip.ZipFile;
import org.jspecify.annotations.Nullable;

/**
 * Digests of local content in the forms an Android device reports for its own copy: the MD5 that
 * {@code md5sum} prints, the MD5 of an APK's v2/v3 signing block, and the manifest digest from an
 * APK's v1 signature file.
 */
@Nullsafe(Nullsafe.Mode.LOCAL)
public class ContentDigests {
  private static final int ZIP_EOCD_MIN_SIZE = 22;
  private static final int ZIP_EOCD_SIGNATURE = 0x06054b50;
  private static final long MAX_CENTRAL_DIRECTORY_BYTES = 1L << 30;
  private static final int APK_SIG_BLOCK_FOOTER_SIZE = 24;
  public static final int MAX_APK_SIGNING_BLOCK_BYTES = 256 * 1024;
  private static final byte[] APK_SIG_BLOCK_MAGIC =
      "APK Sig Block 42".getBytes(StandardCharsets.US_ASCII);
  private static final int APK_SIG_SCHEME_V2_BLOCK_ID = 0x7109871a;
  private static final int APK_SIG_SCHEME_V3_BLOCK_ID = 0xf05368c0;
  private static final int APK_SIG_SCHEME_V31_BLOCK_ID = 0x1b93ad61;

  /**
   * MD5 of {@code file} as lowercase hex, comparable with {@link
   * com.facebook.buck.android.exopackage.AndroidDevice#getContentHash}.
   */
  public static String getContentHash(File file) throws IOException {
    MessageDigest digest = md5();
    try (InputStream input = new FileInputStream(file)) {
      byte[] buffer = new byte[8192];
      int read;
      while ((read = input.read(buffer)) >= 0) {
        digest.update(buffer, 0, read);
      }
    }
    return toHex(digest.digest());
  }

  /**
   * MD5 of {@code contents} as lowercase hex, comparable with {@link
   * com.facebook.buck.android.exopackage.AndroidDevice#getContentHash}.
   */
  public static String getContentHash(byte[] contents) {
    return toHex(md5().digest(contents));
  }

  /**
   * MD5 as lowercase hex of the APK Signing Block (preceding the ZIP Central Directory) when {@code
   * apk} has a well-formed v2/v3 APK Signing Block and no ZIP comment, or {@code null} otherwise.
   *
   * <p>Comparable with the signing-block hash the device installer reads from the end of an
   * installed APK without scanning the full file or relying on v1 JAR signatures.
   */
  public static @Nullable String getApkSigningBlockDigest(File apk) throws IOException {
    try (RandomAccessFile file = new RandomAccessFile(apk, "r")) {
      long fileSize = file.length();
      if (fileSize < ZIP_EOCD_MIN_SIZE) {
        return null;
      }

      byte[] eocdBytes = new byte[ZIP_EOCD_MIN_SIZE];
      file.seek(fileSize - ZIP_EOCD_MIN_SIZE);
      file.readFully(eocdBytes);
      ByteBuffer eocd = ByteBuffer.wrap(eocdBytes).order(ByteOrder.LITTLE_ENDIAN);
      if (eocd.getInt(0) != ZIP_EOCD_SIGNATURE || Short.toUnsignedInt(eocd.getShort(20)) != 0) {
        return null;
      }

      long cdSize = Integer.toUnsignedLong(eocd.getInt(12));
      long cdOffset = Integer.toUnsignedLong(eocd.getInt(16));
      if (cdOffset == 0xFFFFFFFFL
          || cdSize == 0xFFFFFFFFL
          || cdSize >= MAX_CENTRAL_DIRECTORY_BYTES
          || cdOffset + cdSize + ZIP_EOCD_MIN_SIZE != fileSize
          || cdOffset < APK_SIG_BLOCK_FOOTER_SIZE + 8) {
        return null;
      }

      byte[] footerBytes = new byte[APK_SIG_BLOCK_FOOTER_SIZE];
      file.seek(cdOffset - APK_SIG_BLOCK_FOOTER_SIZE);
      file.readFully(footerBytes);
      if (!Arrays.equals(
          footerBytes,
          8,
          APK_SIG_BLOCK_FOOTER_SIZE,
          APK_SIG_BLOCK_MAGIC,
          0,
          APK_SIG_BLOCK_MAGIC.length)) {
        return null;
      }

      long blockSize = ByteBuffer.wrap(footerBytes).order(ByteOrder.LITTLE_ENDIAN).getLong(0);
      if (blockSize < APK_SIG_BLOCK_FOOTER_SIZE
          || blockSize > MAX_APK_SIGNING_BLOCK_BYTES
          || blockSize + 8 > cdOffset) {
        return null;
      }

      int totalBlockBytes = (int) (blockSize + 8);
      byte[] block = new byte[totalBlockBytes];
      file.seek(cdOffset - totalBlockBytes);
      file.readFully(block);
      ByteBuffer buf = ByteBuffer.wrap(block).order(ByteOrder.LITTLE_ENDIAN);
      if (buf.getLong(0) != blockSize) {
        return null;
      }

      if (!containsV2OrV3SignatureBlock(buf, 8, totalBlockBytes - APK_SIG_BLOCK_FOOTER_SIZE)) {
        return null;
      }
      return toHex(md5().digest(block));
    }
  }

  private static boolean containsV2OrV3SignatureBlock(ByteBuffer buf, int start, int end) {
    int pos = start;
    boolean hasSignature = false;
    while (pos < end) {
      if (end - pos < 8) {
        return false;
      }
      long pairLen = buf.getLong(pos);
      pos += 8;
      if (pairLen < 4 || pairLen > end - pos) {
        return false;
      }
      int id = buf.getInt(pos);
      if (pairLen > 4
          && (id == APK_SIG_SCHEME_V2_BLOCK_ID
              || id == APK_SIG_SCHEME_V3_BLOCK_ID
              || id == APK_SIG_SCHEME_V31_BLOCK_ID)) {
        hasSignature = true;
      }
      pos += (int) pairLen;
    }
    return hasSignature && pos == end;
  }

  private static MessageDigest md5() {
    try {
      return MessageDigest.getInstance("MD5");
    } catch (NoSuchAlgorithmException e) {
      throw new IllegalStateException(e);
    }
  }

  private static String toHex(byte[] bytes) {
    StringBuilder hex = new StringBuilder();
    for (byte b : bytes) {
      hex.append(String.format("%02x", b & 0xFF));
    }
    return hex.toString();
  }

  public static String getJarManifestDigest(String packagePath) throws IOException {
    Pattern signatureFilePattern = Pattern.compile("META-INF/[A-Z]+\\.SF");

    ZipFile packageZip = null;
    try {
      packageZip = new ZipFile(packagePath);
      // For each file in the zip.
      for (ZipEntry entry : Collections.list(packageZip.entries())) {
        // Ignore non-signature files.
        if (!signatureFilePattern.matcher(entry.getName()).matches()) {
          continue;
        }

        BufferedReader sigContents = null;
        try {
          sigContents =
              new BufferedReader(
                  new InputStreamReader(Objects.requireNonNull(packageZip.getInputStream(entry))));
          // For each line in the signature file.
          while (true) {
            String line = sigContents.readLine();
            if (line == null || line.equals("")) {
              throw new IllegalArgumentException(
                  "Failed to find manifest digest in " + entry.getName());
            }
            String prefix_sha1 = "SHA1-Digest-Manifest: ";
            String prefix_sha256 = "SHA-256-Digest-Manifest: ";
            if (line.startsWith(prefix_sha1)) {
              return line.substring(prefix_sha1.length());
            } else if (line.startsWith(prefix_sha256)) {
              return line.substring(prefix_sha256.length());
            }
          }
        } finally {
          if (sigContents != null) {
            sigContents.close();
          }
        }
      }
    } finally {
      if (packageZip != null) {
        packageZip.close();
      }
    }

    throw new IllegalArgumentException("Failed to find signature file.");
  }
}

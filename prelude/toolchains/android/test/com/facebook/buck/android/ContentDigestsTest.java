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

import static org.junit.Assert.assertArrayEquals;
import static org.junit.Assert.assertEquals;
import static org.junit.Assert.assertFalse;
import static org.junit.Assert.assertNotEquals;
import static org.junit.Assert.assertNotNull;
import static org.junit.Assert.assertNull;
import static org.junit.Assert.assertTrue;

import com.facebook.buck.android.apk.ApkSignerUtils;
import com.facebook.buck.android.apk.KeystoreProperties;
import java.io.ByteArrayOutputStream;
import java.io.File;
import java.io.InputStream;
import java.nio.ByteBuffer;
import java.nio.ByteOrder;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Paths;
import java.nio.file.StandardCopyOption;
import java.util.Arrays;
import java.util.Collections;
import java.util.Map;
import java.util.TreeMap;
import java.util.zip.ZipEntry;
import java.util.zip.ZipFile;
import java.util.zip.ZipOutputStream;
import org.junit.Rule;
import org.junit.Test;
import org.junit.rules.TemporaryFolder;

/**
 * The manifest digest that the installer compares, for apks signed as Buck signs them: the same apk
 * keeps its digest, and a changed resource changes it. The unsigned apks in {@code
 * manifest_digest/} come from aapt2 and differ from {@code base.apk} in one resource each (see
 * BUCK).
 */
public class ContentDigestsTest {

  @Rule public TemporaryFolder temp = new TemporaryFolder();

  @Test
  public void theSameApkSignedAgainHasTheSameManifestDigest() throws Exception {
    assertEquals(manifestDigest("base.apk"), manifestDigest("base.apk"));
  }

  @Test
  public void aChangedStringChangesTheManifestDigest() throws Exception {
    assertOnlyEntryDiffers("base.apk", "string.apk", "resources.arsc");
    assertNotEquals(manifestDigest("base.apk"), manifestDigest("string.apk"));
  }

  @Test
  public void aChangedDrawableChangesTheManifestDigest() throws Exception {
    assertOnlyEntryDiffers("base.apk", "drawable.apk", "res/drawable/icon.png");
    assertNotEquals(manifestDigest("base.apk"), manifestDigest("drawable.apk"));
  }

  @Test
  public void theSameV2OnlyApkSignedAgainHasTheSameSigningBlockDigest() throws Exception {
    String first = signingBlockDigest("base.apk", false);
    String second = signingBlockDigest("base.apk", false);
    assertNotNull(first);
    assertTrue(first.matches("[0-9a-f]{32}"));
    assertEquals(first, second);
  }

  @Test
  public void aChangedStringChangesTheSigningBlockDigest() throws Exception {
    assertOnlyEntryDiffers("base.apk", "string.apk", "resources.arsc");
    assertNotEquals(signingBlockDigest("base.apk", false), signingBlockDigest("string.apk", false));
  }

  @Test
  public void aChangedDrawableChangesTheSigningBlockDigest() throws Exception {
    assertOnlyEntryDiffers("base.apk", "drawable.apk", "res/drawable/icon.png");
    assertNotEquals(
        signingBlockDigest("base.apk", false), signingBlockDigest("drawable.apk", false));
  }

  @Test
  public void unsignedApkHasNoSigningBlockDigest() throws Exception {
    assertNull(ContentDigests.getApkSigningBlockDigest(copyOf("base.apk")));
  }

  @Test
  public void v1AndV2SignedApkHasBothDigests() throws Exception {
    File signed = signApk("base.apk", true);
    assertNotNull(ContentDigests.getApkSigningBlockDigest(signed));
    assertNotNull(ContentDigests.getJarManifestDigest(signed.getPath()));
  }

  @Test
  public void rejectsApkWithZipComment() throws Exception {
    File apk = temp.newFile();
    byte[] valid = buildSyntheticApk(0x7109871a, new byte[] {1, 2, 3, 4});
    byte[] withComment = Arrays.copyOf(valid, valid.length + 3);
    ByteBuffer.wrap(withComment, valid.length - 22, 22)
        .slice()
        .order(ByteOrder.LITTLE_ENDIAN)
        .putShort(20, (short) 3);
    Files.write(apk.toPath(), withComment);
    assertNull(ContentDigests.getApkSigningBlockDigest(apk));
  }

  @Test
  public void rejectsApkWithTrailingBytesAfterEocd() throws Exception {
    File apk = temp.newFile();
    byte[] valid = buildSyntheticApk(0x7109871a, new byte[] {1, 2, 3, 4});
    byte[] shifted = new byte[valid.length + 4];
    System.arraycopy(valid, 0, shifted, 0, valid.length);
    Files.write(apk.toPath(), shifted);
    assertNull(ContentDigests.getApkSigningBlockDigest(apk));
  }

  @Test
  public void rejectsZip64SentinelCdOffset() throws Exception {
    File apk = temp.newFile();
    byte[] valid = buildSyntheticApk(0x7109871a, new byte[] {1, 2, 3, 4});
    ByteBuffer.wrap(valid, valid.length - 22, 22)
        .slice()
        .order(ByteOrder.LITTLE_ENDIAN)
        .putInt(16, 0xFFFFFFFF);
    Files.write(apk.toPath(), valid);
    assertNull(ContentDigests.getApkSigningBlockDigest(apk));
  }

  @Test
  public void rejectsCdOffsetTooSmallForSigningBlock() throws Exception {
    File apk = temp.newFile();
    byte[] bytes = new byte[40];
    ByteBuffer eocd =
        ByteBuffer.wrap(bytes, bytes.length - 22, 22).slice().order(ByteOrder.LITTLE_ENDIAN);
    eocd.putInt(0, 0x06054b50);
    eocd.putInt(12, 0);
    eocd.putInt(16, 18); // cdOffset + cdSize + 22 == 40, but cdOffset < 32
    Files.write(apk.toPath(), bytes);
    assertNull(ContentDigests.getApkSigningBlockDigest(apk));
  }

  @Test
  public void rejectsSigningBlockExceedingMaxSize() throws Exception {
    File apk = temp.newFile();
    byte[] hugePayload = new byte[ContentDigests.MAX_APK_SIGNING_BLOCK_BYTES];
    Files.write(apk.toPath(), buildSyntheticApk(0x7109871a, hugePayload));
    assertNull(ContentDigests.getApkSigningBlockDigest(apk));
  }

  @Test
  public void rejectsSigningBlockLargerThanCdOffset() throws Exception {
    File apk = temp.newFile();
    byte[] valid = buildSyntheticApk(0x7109871a, new byte[] {1, 2, 3, 4});
    int cdOffset =
        ByteBuffer.wrap(valid, valid.length - 22, 22)
            .slice()
            .order(ByteOrder.LITTLE_ENDIAN)
            .getInt(16);
    ByteBuffer.wrap(valid, cdOffset - 24, 8)
        .slice()
        .order(ByteOrder.LITTLE_ENDIAN)
        .putLong(0, cdOffset + 16L);
    Files.write(apk.toPath(), valid);
    assertNull(ContentDigests.getApkSigningBlockDigest(apk));
  }

  @Test
  public void rejectsMismatchedLeadingAndTrailingBlockSize() throws Exception {
    File apk = temp.newFile();
    byte[] valid = buildSyntheticApk(0x7109871a, new byte[] {1, 2, 3, 4});
    int cdOffset =
        ByteBuffer.wrap(valid, valid.length - 22, 22)
            .slice()
            .order(ByteOrder.LITTLE_ENDIAN)
            .getInt(16);
    long blockSize =
        ByteBuffer.wrap(valid, cdOffset - 24, 8).slice().order(ByteOrder.LITTLE_ENDIAN).getLong(0);
    ByteBuffer.wrap(valid, cdOffset - (int) blockSize - 8, 8)
        .slice()
        .order(ByteOrder.LITTLE_ENDIAN)
        .putLong(0, blockSize + 1);
    Files.write(apk.toPath(), valid);
    assertNull(ContentDigests.getApkSigningBlockDigest(apk));
  }

  @Test
  public void rejectsSigningBlockWithoutV2OrV3Signature() throws Exception {
    File apk = temp.newFile();
    // Verity padding block ID (0x42726577) only, no v2/v3 signature entry.
    Files.write(apk.toPath(), buildSyntheticApk(0x42726577, new byte[] {0, 0, 0, 0}));
    assertNull(ContentDigests.getApkSigningBlockDigest(apk));
  }

  @Test
  public void rejectsEmptyV2SignaturePair() throws Exception {
    File apk = temp.newFile();
    Files.write(apk.toPath(), buildSyntheticApk(0x7109871a, new byte[0]));
    assertNull(ContentDigests.getApkSigningBlockDigest(apk));
  }

  @Test
  public void rejectsMalformedSigningBlockPairWalk() throws Exception {
    // 1) pairLen < 4
    File tooShortPair = temp.newFile();
    ByteBuffer badLen = ByteBuffer.allocate(12).order(ByteOrder.LITTLE_ENDIAN);
    badLen.putLong(3L).putInt(0x7109871a);
    Files.write(tooShortPair.toPath(), buildSyntheticApkWithRawPairs(badLen.array()));
    assertNull(ContentDigests.getApkSigningBlockDigest(tooShortPair));

    // 2) pairLen overruns pairs region
    File overrunPair = temp.newFile();
    ByteBuffer overrun = ByteBuffer.allocate(16).order(ByteOrder.LITTLE_ENDIAN);
    overrun.putLong(100L).putInt(0x7109871a).putInt(42);
    Files.write(overrunPair.toPath(), buildSyntheticApkWithRawPairs(overrun.array()));
    assertNull(ContentDigests.getApkSigningBlockDigest(overrunPair));

    // 3) trailing < 8 bytes after a valid v2 pair
    File trailingBytes = temp.newFile();
    ByteBuffer trailing = ByteBuffer.allocate(20).order(ByteOrder.LITTLE_ENDIAN);
    trailing.putLong(8L).putInt(0x7109871a).putInt(1).putInt(0);
    Files.write(trailingBytes.toPath(), buildSyntheticApkWithRawPairs(trailing.array()));
    assertNull(ContentDigests.getApkSigningBlockDigest(trailingBytes));
  }

  @Test
  public void acceptsV3AndV31SigningBlocks() throws Exception {
    File v3 = temp.newFile();
    Files.write(v3.toPath(), buildSyntheticApk(0xf05368c0, new byte[] {1, 2, 3, 4}));
    String v3Digest = ContentDigests.getApkSigningBlockDigest(v3);
    assertNotNull(v3Digest);
    assertTrue(v3Digest.matches("[0-9a-f]{32}"));

    File v31 = temp.newFile();
    Files.write(v31.toPath(), buildSyntheticApk(0x1b93ad61, new byte[] {5, 6, 7, 8}));
    String v31Digest = ContentDigests.getApkSigningBlockDigest(v31);
    assertNotNull(v31Digest);
    assertTrue(v31Digest.matches("[0-9a-f]{32}"));
    assertNotEquals(v3Digest, v31Digest);
  }

  private static byte[] buildSyntheticApk(int blockId, byte[] payload) throws Exception {
    ByteBuffer pairs = ByteBuffer.allocate(12 + payload.length).order(ByteOrder.LITTLE_ENDIAN);
    pairs.putLong(4L + payload.length);
    pairs.putInt(blockId);
    pairs.put(payload);
    return buildSyntheticApkWithRawPairs(pairs.array());
  }

  private static byte[] buildSyntheticApkWithRawPairs(byte[] rawPairs) throws Exception {
    ByteArrayOutputStream rawZip = new ByteArrayOutputStream();
    try (ZipOutputStream zos = new ZipOutputStream(rawZip)) {
      zos.putNextEntry(new ZipEntry("classes.dex"));
      zos.write("dex-bytes".getBytes(StandardCharsets.UTF_8));
      zos.closeEntry();
    }
    byte[] zipBytes = rawZip.toByteArray();
    int cdOffset =
        ByteBuffer.wrap(zipBytes, zipBytes.length - 22, 22)
            .slice()
            .order(ByteOrder.LITTLE_ENDIAN)
            .getInt(16);
    byte[] cdAndEocd = Arrays.copyOfRange(zipBytes, cdOffset, zipBytes.length);

    long blockSize = rawPairs.length + 24L;
    ByteBuffer block = ByteBuffer.allocate((int) (blockSize + 8L)).order(ByteOrder.LITTLE_ENDIAN);
    block.putLong(blockSize);
    block.put(rawPairs);
    block.putLong(blockSize);
    block.put("APK Sig Block 42".getBytes(StandardCharsets.US_ASCII));

    ByteBuffer.wrap(cdAndEocd, cdAndEocd.length - 22, 22)
        .slice()
        .order(ByteOrder.LITTLE_ENDIAN)
        .putInt(16, cdOffset + block.capacity());

    ByteArrayOutputStream out = new ByteArrayOutputStream();
    out.write(zipBytes, 0, cdOffset);
    out.write(block.array());
    out.write(cdAndEocd);
    return out.toByteArray();
  }

  /** Signs {@code apk} with {@link ApkSignerUtils}, as Buck signs apks, and reads its digest. */
  private String manifestDigest(String apk) throws Exception {
    return ContentDigests.getJarManifestDigest(signApk(apk, true).getPath());
  }

  private String signingBlockDigest(String apk, boolean v1SigningEnabled) throws Exception {
    return ContentDigests.getApkSigningBlockDigest(signApk(apk, v1SigningEnabled));
  }

  private File signApk(String apk, boolean v1SigningEnabled) throws Exception {
    File signed = temp.newFile();
    try (InputStream keystore = resource("keystore.p12")) {
      ApkSignerUtils.signApkFile(
          copyOf(apk),
          signed,
          ApkSignerUtils.getSignerConfigs(
              new KeystoreProperties(Paths.get("keystore.p12"), "android", "android", "test"),
              keystore),
          v1SigningEnabled);
    }
    return signed;
  }

  private void assertOnlyEntryDiffers(String apk, String other, String entry) throws Exception {
    Map<String, byte[]> entries = entries(apk);
    Map<String, byte[]> otherEntries = entries(other);
    assertEquals(entries.keySet(), otherEntries.keySet());
    for (String name : entries.keySet()) {
      if (name.equals(entry)) {
        assertFalse(name, Arrays.equals(entries.get(name), otherEntries.get(name)));
      } else {
        assertArrayEquals(name, entries.get(name), otherEntries.get(name));
      }
    }
  }

  private Map<String, byte[]> entries(String apk) throws Exception {
    Map<String, byte[]> entries = new TreeMap<>();
    try (ZipFile zip = new ZipFile(copyOf(apk))) {
      for (ZipEntry entry : Collections.list(zip.entries())) {
        try (InputStream contents = zip.getInputStream(entry)) {
          entries.put(entry.getName(), contents.readAllBytes());
        }
      }
    }
    return entries;
  }

  private File copyOf(String name) throws Exception {
    File copy = temp.newFile();
    try (InputStream contents = resource(name)) {
      Files.copy(contents, copy.toPath(), StandardCopyOption.REPLACE_EXISTING);
    }
    return copy;
  }

  private static InputStream resource(String name) {
    InputStream contents = ContentDigestsTest.class.getResourceAsStream("manifest_digest/" + name);
    if (contents == null) {
      throw new IllegalStateException("Missing test resource manifest_digest/" + name);
    }
    return contents;
  }
}

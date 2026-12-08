/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

package com.facebook.buck.android.bundle;

import com.facebook.buck.util.zip.CustomZipEntry;
import com.facebook.buck.util.zip.CustomZipOutputStream;
import com.facebook.buck.util.zip.DeflatedZipEntries;
import com.facebook.buck.util.zip.ZipOutputStreams;
import com.facebook.infer.annotation.Nullsafe;
import java.io.BufferedOutputStream;
import java.io.ByteArrayInputStream;
import java.io.IOException;
import java.io.InputStream;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.ArrayDeque;
import java.util.Enumeration;
import java.util.Objects;
import java.util.concurrent.ExecutionException;
import java.util.concurrent.ExecutorService;
import java.util.concurrent.Executors;
import java.util.concurrent.Future;
import java.util.zip.Deflater;
import java.util.zip.ZipEntry;
import java.util.zip.ZipFile;
import org.jetbrains.annotations.Nullable;

/**
 * Recompresses an uncompressed AAB zip archive into a deflated archive using a fixed worker pool
 * while preserving entry order and bounding in-flight memory.
 */
@Nullsafe(Nullsafe.Mode.LOCAL)
final class BundleZipRecompressor {
  private static final long MAX_BUDGET_BYTES = 512L << 20;
  private static final int STREAM_BUFFER_BYTES = 64 * 1024;

  private BundleZipRecompressor() {}

  static void compress(Path inputZip, Path outputZip, int compressionThreads) throws IOException {
    compress(inputZip, outputZip, compressionThreads, defaultBudgetBytes());
  }

  static void compress(Path inputZip, Path outputZip, int compressionThreads, long budgetBytes)
      throws IOException {
    if (compressionThreads < 1) {
      throw new IllegalArgumentException(
          "compressionThreads must be positive, got: " + compressionThreads);
    }
    int maxBufferedEntry = (int) Math.min(Integer.MAX_VALUE - 16, Math.max(1L, budgetBytes / 2));
    ExecutorService pool =
        Executors.newFixedThreadPool(
            compressionThreads,
            r -> {
              Thread t = new Thread(r, "bundle-builder-deflate");
              t.setDaemon(true);
              return t;
            });
    ArrayDeque<PendingEntry> pending = new ArrayDeque<>();
    long pendingBytes = 0;
    boolean completedNormally = false;
    try (ZipFile zipFile = new ZipFile(inputZip.toFile());
        CustomZipOutputStream out =
            ZipOutputStreams.newOutputStream(
                new BufferedOutputStream(Files.newOutputStream(outputZip), 256 * 1024))) {
      byte[] streamBuf = new byte[STREAM_BUFFER_BYTES];
      Enumeration<? extends ZipEntry> entries = zipFile.entries();
      while (entries.hasMoreElements()) {
        ZipEntry srcEntry = entries.nextElement();
        CustomZipEntry outEntry = new CustomZipEntry(srcEntry.getName());
        outEntry.setTime(0);

        if (srcEntry.isDirectory()) {
          outEntry.setMethod(ZipEntry.STORED);
          outEntry.setSize(0);
          outEntry.setCompressedSize(0);
          outEntry.setCrc(0);
          pending.add(new PendingEntry(outEntry, 0, null));
          pendingBytes = drainReady(out, pending, pendingBytes);
          continue;
        }

        long entrySize = srcEntry.getSize();
        if (entrySize < 0 || entrySize > maxBufferedEntry) {
          // True O(1)-memory streaming deflate for oversized entries so peak heap stays bounded.
          pendingBytes = drain(out, pending, pendingBytes, -1);
          outEntry.setMethod(ZipEntry.DEFLATED);
          out.putNextEntry(outEntry);
          try (InputStream in = Objects.requireNonNull(zipFile.getInputStream(srcEntry))) {
            int count;
            while ((count = in.read(streamBuf)) != -1) {
              out.write(streamBuf, 0, count);
            }
          }
          out.closeEntry();
          continue;
        }

        byte[] data = readExactBytes(zipFile, srcEntry, (int) entrySize);
        Future<DeflatedZipEntries.Deflated> future =
            pool.submit(
                () ->
                    DeflatedZipEntries.deflate(
                        new ByteArrayInputStream(data), Deflater.DEFAULT_COMPRESSION));
        // Account for both raw and worst-case deflated bytes in flight.
        long cost = Math.max(1L, 2L * data.length);
        pending.add(new PendingEntry(outEntry, cost, future));
        pendingBytes += cost;
        pendingBytes = drainReady(out, pending, pendingBytes);
        pendingBytes = drain(out, pending, pendingBytes, budgetBytes);
      }
      drain(out, pending, pendingBytes, -1);
      completedNormally = true;
    } finally {
      if (!completedNormally) {
        for (PendingEntry p : pending) {
          if (p.deflated != null) {
            p.deflated.cancel(true);
          }
        }
        pool.shutdownNow();
      } else {
        pool.shutdown();
      }
    }
  }

  private static long defaultBudgetBytes() {
    return Math.min(Runtime.getRuntime().maxMemory() / 4, MAX_BUDGET_BYTES);
  }

  private static byte[] readExactBytes(ZipFile zipFile, ZipEntry entry, int size)
      throws IOException {
    byte[] data = new byte[size];
    int offset = 0;
    try (InputStream in = Objects.requireNonNull(zipFile.getInputStream(entry))) {
      while (offset < size) {
        int read = in.read(data, offset, size - offset);
        if (read == -1) {
          throw new IOException(
              "Unexpected EOF reading " + entry.getName() + " at " + offset + "/" + size);
        }
        offset += read;
      }
    }
    return data;
  }

  private static long drainReady(
      CustomZipOutputStream out, ArrayDeque<PendingEntry> pending, long pendingBytes)
      throws IOException {
    while (!pending.isEmpty()) {
      Future<DeflatedZipEntries.Deflated> head =
          Objects.requireNonNull(pending.peekFirst()).deflated;
      if (head != null && !head.isDone()) {
        return pendingBytes;
      }
      pendingBytes = writeHead(out, pending, pendingBytes);
    }
    return pendingBytes;
  }

  private static long drain(
      CustomZipOutputStream out, ArrayDeque<PendingEntry> pending, long pendingBytes, long budget)
      throws IOException {
    while (!pending.isEmpty() && pendingBytes > budget) {
      pendingBytes = writeHead(out, pending, pendingBytes);
    }
    return pendingBytes;
  }

  private static long writeHead(
      CustomZipOutputStream out, ArrayDeque<PendingEntry> pending, long pendingBytes)
      throws IOException {
    PendingEntry p = pending.removeFirst();
    pendingBytes -= p.cost;
    Future<DeflatedZipEntries.Deflated> deflated = p.deflated;
    if (deflated == null) {
      out.putNextEntry(p.entry);
      out.closeEntry();
      return pendingBytes;
    }
    DeflatedZipEntries.Deflated result;
    try {
      result = deflated.get();
    } catch (InterruptedException e) {
      Thread.currentThread().interrupt();
      throw new IOException("Interrupted while deflating " + p.entry.getName(), e);
    } catch (ExecutionException e) {
      throw new IOException("Failed to deflate " + p.entry.getName(), e.getCause());
    }
    DeflatedZipEntries.write(out, p.entry, result);
    return pendingBytes;
  }

  private static final class PendingEntry {
    final CustomZipEntry entry;
    final long cost;
    @Nullable final Future<DeflatedZipEntries.Deflated> deflated;

    PendingEntry(
        CustomZipEntry entry, long cost, @Nullable Future<DeflatedZipEntries.Deflated> deflated) {
      this.entry = entry;
      this.cost = cost;
      this.deflated = deflated;
    }
  }
}

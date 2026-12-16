/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

package com.facebook.buck.testrunner.reportlayer;

import com.facebook.buck.testrunner.InstrumentationTestRunner;
import com.facebook.infer.annotation.Nullsafe;
import java.net.URI;
import java.nio.file.FileSystem;
import java.nio.file.FileSystems;
import java.nio.file.Files;
import java.nio.file.Path;
import java.nio.file.StandardCopyOption;
import java.util.HashMap;
import java.util.Iterator;

/** report layer to collect tombstones and ANR traces to TRA after tests finish */
@Nullsafe(Nullsafe.Mode.LOCAL)
public class TombstonesReportLayer extends ReportLayer {

  private static final String TOMBSTONE_REMOTE_PATH = "/data/tombstones/";

  // ANR all-thread dumps land here, not in /data/tombstones.
  private static final String ANR_TRACES_REMOTE_PATH = "/data/anr/";

  public static final String ARG = "--collect-tombstones";

  private final boolean collectAlways;

  public TombstonesReportLayer(InstrumentationTestRunner runner, boolean collectAlways) {
    super(runner);
    this.collectAlways = collectAlways;
  }

  @Override
  public void initialize() {}

  @Override
  public void report() {
    if (this.collectAlways || this.runner.hasTestRunFailed()) {
      try {
        this.collectDir(TOMBSTONE_REMOTE_PATH, "Zip file with all tombstones", "tombstones.zip");
      } catch (Exception e) {
        System.err.printf("Failed to collect tombstones with error: %s\n", e);
      }
      try {
        this.collectDir(ANR_TRACES_REMOTE_PATH, "Zip file with all ANR traces", "anr_traces.zip");
      } catch (Exception e) {
        System.err.printf("Failed to collect ANR traces with error: %s\n", e);
      }
    }
  }

  private void collectDir(String remotePath, String description, String zipName) throws Exception {
    if (!this.runner.directoryExists(remotePath)) {
      return;
    }
    Path tmp = Files.createTempDirectory("ait-device-dir-");
    if (!Files.exists(tmp)) {
      Files.createDirectory(tmp);
    }
    this.runner.pullDir(remotePath, tmp.toString());

    // check whether the dir is empty
    if (Files.list(tmp).count() == 0) {
      return;
    }

    Path artifact_path = this.runner.createTRA("generic_blob", description, zipName);
    if (null == artifact_path) {
      // we cannot report to TRA, because the dir is not known. So skip it.
      return;
    }

    // pack them into a zip
    URI uri = URI.create("jar:" + artifact_path.toUri());
    HashMap<String, String> env = new HashMap<>();
    env.put("create", "true");
    try (FileSystem zipfs = FileSystems.newFileSystem(uri, env)) {
      Iterator<Path> files = Files.walk(tmp).filter(Files::isRegularFile).iterator();
      while (files.hasNext()) {
        Path path = files.next();
        Path target = zipfs.getPath(tmp.relativize(path).toString());
        if (null != target.getParent()) {
          Files.createDirectory(target.getParent());
        }
        Files.copy(path, target, StandardCopyOption.REPLACE_EXISTING);
      }
    }
  }
}

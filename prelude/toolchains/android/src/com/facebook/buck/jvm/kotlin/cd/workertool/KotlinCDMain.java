/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

package com.facebook.buck.jvm.kotlin.cd.workertool;

import com.facebook.buck.core.util.log.Logger;
import com.facebook.buck.jvm.cd.CompilerDaemonLoggerUtil;
import com.facebook.buck.jvm.cd.CompilerDaemonRunner;
import com.facebook.buck.jvm.cd.ErrorInterceptor;
import com.facebook.buck.jvm.kotlin.cd.analytics.WorkerKind;
import com.facebook.buck.jvm.kotlin.cd.analytics.WorkerWarmth;
import com.facebook.infer.annotation.Nullsafe;
import com.google.common.collect.ImmutableMap;
import java.io.IOException;
import java.util.logging.Level;

/**
 * KotlinCD main class.
 *
 * <p>This provides a simple executable that can run any of the kotlincd actions.
 */
@Nullsafe(Nullsafe.Mode.LOCAL)
public class KotlinCDMain {
  private static final String LOG_PATH = "buck-out/v2/kotlincd";

  /** Main entrypoint of KotlinCD worker tool. */
  public static void main(String[] args) throws IOException {
    try {
      WorkerWarmth.CURRENT.mainStarted(WorkerKind.ONESHOT);
      KotlinCDCommand.prewarmCommandParsing();
      ImmutableMap<String, String> env = ImmutableMap.copyOf(System.getenv());
      // Nothing collects a log file from a Remote Execution sandbox.
      if (!env.containsKey("INSIDE_RE_WORKER")) {
        CompilerDaemonLoggerUtil.setDefaultLogger("kotlincd_worker", LOG_PATH);
      }
      CompilerDaemonLoggerUtil.setConsoleHandlerLogLevelTo(Level.WARNING);
      KotlinCDCommand command = new KotlinCDCommand(args, env);
      WorkerWarmth.CURRENT.requestParsed();
      Logger logger = Logger.get(KotlinCDMain.class.getName());
      logger.info(String.format("Starting KotlinCDWorkerTool %s", command));
      System.setErr(new ErrorInterceptor());
      Runtime.getRuntime()
          .addShutdownHook(
              new Thread(
                  () -> {
                    System.out.flush();
                    System.err.flush();
                    // Your shutdown logic here...
                  }));
      CompilerDaemonRunner.run(command);
      command.postExecute();
      System.err.println("KotlinCDWorkerTool succeeded!");
      System.exit(0);
    } catch (Exception e) {
      System.err.println("KotlinCDWorkerTool failed: " + e.getMessage());
    }
    System.exit(2);
  }
}

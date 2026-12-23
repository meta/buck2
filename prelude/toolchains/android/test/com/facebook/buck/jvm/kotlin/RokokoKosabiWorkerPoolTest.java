/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

package com.facebook.buck.jvm.kotlin;

import static org.junit.Assert.assertEquals;
import static org.junit.Assert.assertFalse;
import static org.junit.Assert.assertTrue;

import com.facebook.buck.core.filesystems.AbsPath;
import com.facebook.buck.jvm.kotlin.RokokoKosabiWorkerPool.ExecutionOutcome;
import com.google.common.collect.ImmutableList;
import java.io.IOException;
import java.nio.file.Files;
import java.nio.file.Path;
import java.nio.file.attribute.PosixFilePermissions;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.ExecutorService;
import java.util.concurrent.Executors;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.atomic.AtomicLong;
import org.junit.Rule;
import org.junit.Test;
import org.junit.rules.TemporaryFolder;

public class RokokoKosabiWorkerPoolTest {
  private static final long HOLDER_TIMEOUT_MS = 15_000;

  @Rule public TemporaryFolder temporaryFolder = new TemporaryFolder();

  @Test(timeout = 25_000)
  public void queuedRequestGetsFreshCompileBudgetAfterPermit() throws Exception {
    Path root = temporaryFolder.getRoot().toPath();
    AbsPath worker = writeWorker(root);
    AtomicLong clock = new AtomicLong();
    ExecutorService callers = Executors.newFixedThreadPool(2);
    try (var pool = withClock(clock)) {
      var holder = callers.submit(() -> execute(pool, worker, "hold", HOLDER_TIMEOUT_MS));
      try {
        awaitFile(root.resolve("started"));
        var waiterThread = new CompletableFuture<Thread>();
        var waiter =
            callers.submit(
                () -> {
                  waiterThread.complete(Thread.currentThread());
                  return execute(pool, worker, "compile", 10_000);
                });
        Thread thread = waiterThread.get(5, TimeUnit.SECONDS);
        long deadline = System.nanoTime() + TimeUnit.SECONDS.toNanos(5);
        while (thread.getState() != Thread.State.TIMED_WAITING && System.nanoTime() < deadline) {
          Thread.sleep(5);
        }
        assertEquals(
            "Waiter must be blocked on the occupied permit",
            Thread.State.TIMED_WAITING,
            thread.getState());
        clock.addAndGet(TimeUnit.SECONDS.toNanos(6));
        Files.createFile(root.resolve("release"));
        assertEquals(ExecutionOutcome.Kind.COMPLETED, holder.get(5, TimeUnit.SECONDS).kind);
        awaitFile(root.resolve("compile-pid"));
        clock.addAndGet(TimeUnit.SECONDS.toNanos(6));
        Files.createFile(root.resolve("compile-release"));
        ExecutionOutcome result = waiter.get(5, TimeUnit.SECONDS);
        assertEquals(result.errorMessage, ExecutionOutcome.Kind.COMPLETED, result.kind);
        assertEquals(0, result.exitCode);
        assertEquals("Only compile time is reported", 6_000L, result.roundTripMs);
      } finally {
        Files.writeString(root.resolve("release"), "");
        Files.writeString(root.resolve("compile-release"), "");
      }
    } finally {
      callers.shutdownNow();
    }
  }

  @Test(timeout = 20_000)
  public void permitTimeoutReportsQueueWaitWithoutKillingTheHolder() throws Exception {
    Path root = temporaryFolder.getRoot().toPath();
    AbsPath worker = writeWorker(root);
    ExecutorService callers = Executors.newSingleThreadExecutor();
    try (var pool = new RokokoKosabiWorkerPool(1, 50, 60_000, false)) {
      var holder = callers.submit(() -> execute(pool, worker, "hold", HOLDER_TIMEOUT_MS));
      try {
        awaitFile(root.resolve("started"));
        ExecutionOutcome result = execute(pool, worker, "fast", 150);
        assertEquals(ExecutionOutcome.Kind.PERMIT_TIMEOUT, result.kind);
        assertEquals("No compiler round trip started", 0L, result.roundTripMs);
        assertFalse("The holder is still blocked in the compiler", holder.isDone());
        assertTrue(
            result.errorMessage,
            result.errorMessage.matches(
                "rokoko-kosabi worker pool saturated: permit wait timeout \\(permit_wait_ms=[0-9]+,"
                    + " compile_budget_ms=150\\)"));
        long waitedMs =
            Long.parseLong(result.errorMessage.split("permit_wait_ms=")[1].split(",")[0]);
        assertTrue("Permit wait took only " + waitedMs + "ms", waitedMs >= 150);
      } finally {
        Files.writeString(root.resolve("release"), "");
      }
      assertEquals(ExecutionOutcome.Kind.COMPLETED, holder.get(5, TimeUnit.SECONDS).kind);
    } finally {
      callers.shutdownNow();
    }
  }

  @Test(timeout = 20_000)
  public void compileTimeoutReportsBudgetAndRoundTripExcludingCleanup() throws Exception {
    Path root = temporaryFolder.getRoot().toPath();
    AbsPath worker = writeWorker(root);
    AtomicLong clock = new AtomicLong();
    ExecutorService caller = Executors.newSingleThreadExecutor();
    try (var pool = withClock(clock)) {
      // Identical clock ticks legitimately produce zero on an exact round trip.
      ExecutionOutcome fast = execute(pool, worker, "fast", 5_000);
      assertEquals(ExecutionOutcome.Kind.COMPLETED, fast.kind);
      assertEquals(0L, fast.roundTripMs);
      var request = caller.submit(() -> execute(pool, worker, "compile", 10_000));
      Path pidFile = root.resolve("compile-pid");
      awaitFile(pidFile);
      ProcessHandle child = recordedChild(pidFile);
      clock.addAndGet(TimeUnit.SECONDS.toNanos(10));
      Files.createFile(root.resolve("compile-release"));
      ExecutionOutcome result = request.get(5, TimeUnit.SECONDS);
      assertEquals(ExecutionOutcome.Kind.TIMEOUT, result.kind);
      assertEquals(
          "rokoko-kosabi worker compile timeout (permit_wait_ms=0, compile_budget_ms=10000)",
          result.errorMessage);
      assertEquals(10_000L, result.roundTripMs);
      assertFalse("Timed-out child must exit", child.isAlive());
    } finally {
      caller.shutdownNow();
    }
  }

  @Test(timeout = 25_000)
  public void retrySharesOriginalCompileDeadline() throws Exception {
    verifyRetry(true);
  }

  @Test(timeout = 25_000)
  public void successfulRetryReportsOnlyTheSuccessfulExchange() throws Exception {
    verifyRetry(false);
  }

  private void verifyRetry(boolean exhaustBudget) throws Exception {
    Path root = temporaryFolder.getRoot().toPath();
    AbsPath worker = writeWorker(root);
    AtomicLong clock = new AtomicLong();
    ExecutorService caller = Executors.newSingleThreadExecutor();
    try (var pool = withClock(clock)) {
      assertEquals(ExecutionOutcome.Kind.COMPLETED, execute(pool, worker, "fast", 5_000).kind);
      var request = caller.submit(() -> execute(pool, worker, "retry", 20_000));
      awaitFile(root.resolve("retry-first"));
      ProcessHandle original = recordedChild(root.resolve("retry-first"));
      clock.addAndGet(TimeUnit.SECONDS.toNanos(10));
      Files.createFile(root.resolve("retry-first-release"));
      awaitFile(root.resolve("retry-second"));
      ProcessHandle replacement = recordedChild(root.resolve("retry-second"));
      assertFalse("Invalid-response child must exit", original.isAlive());
      assertTrue(replacement.isAlive());
      clock.addAndGet(TimeUnit.SECONDS.toNanos(exhaustBudget ? 10 : 3));
      Files.createFile(root.resolve("retry-second-release"));
      ExecutionOutcome result = request.get(5, TimeUnit.SECONDS);
      if (exhaustBudget) {
        assertEquals(ExecutionOutcome.Kind.TIMEOUT, result.kind);
        assertEquals(20_000L, result.roundTripMs);
        assertFalse("Retry child must exit", replacement.isAlive());
      } else {
        assertEquals(ExecutionOutcome.Kind.COMPLETED, result.kind);
        assertEquals(3_000L, result.roundTripMs);
        assertTrue("Successful retry worker stays usable", replacement.isAlive());
      }
      assertEquals(ExecutionOutcome.Kind.COMPLETED, execute(pool, worker, "fast", 5_000).kind);
    } finally {
      caller.shutdownNow();
    }
  }

  private static RokokoKosabiWorkerPool withClock(AtomicLong clock) {
    return new RokokoKosabiWorkerPool(1, 50, 60_000, 16, false, clock::get);
  }

  @Test(timeout = 20_000)
  public void stalledWriteTimesOutKillsChildAndReleasesPermit() throws Exception {
    Path root = temporaryFolder.getRoot().toPath();
    AbsPath worker = writeWorker(root);
    ExecutorService caller = Executors.newSingleThreadExecutor();
    try (var pool = new RokokoKosabiWorkerPool(1, 50, 60_000, false)) {
      assertEquals(
          ExecutionOutcome.Kind.COMPLETED, execute(pool, worker, "stop-reading", 5_000).kind);
      ProcessHandle child = recordedChild(root.resolve("stalled-pid"));
      try {
        assertTrue(child.isAlive());
        var request =
            caller.submit(
                () -> pool.execute(worker, ImmutableList.of("fast", "x".repeat(1024 * 1024)), 750));
        ExecutionOutcome result = request.get(5, TimeUnit.SECONDS);
        assertEquals(result.errorMessage, ExecutionOutcome.Kind.TIMEOUT, result.kind);
        assertFalse("Timed-out child must exit", child.isAlive());
        assertEquals(ExecutionOutcome.Kind.COMPLETED, execute(pool, worker, "fast", 5_000).kind);
      } finally {
        if (child.isAlive()) {
          child.destroyForcibly();
        }
      }
    } finally {
      caller.shutdownNow();
    }
  }

  private static ProcessHandle recordedChild(Path pidFile) throws IOException {
    return ProcessHandle.of(Long.parseLong(Files.readString(pidFile))).orElseThrow();
  }

  private static ExecutionOutcome execute(
      RokokoKosabiWorkerPool pool, AbsPath worker, String request, long timeoutMs) {
    return pool.execute(worker, ImmutableList.of(request), timeoutMs);
  }

  private static void awaitFile(Path marker) throws InterruptedException {
    long deadline = System.nanoTime() + TimeUnit.SECONDS.toNanos(5);
    while (!Files.exists(marker) && System.nanoTime() < deadline) {
      Thread.sleep(5);
    }
    assertTrue("Worker did not create " + marker, Files.exists(marker));
  }

  private static AbsPath writeWorker(Path root) throws IOException {
    Path bin = root.resolve("worker.py");
    Files.writeString(
        bin,
        "#!/usr/bin/python3\n"
            + "import json, os, pathlib, sys, time\n"
            + "root = pathlib.Path(__file__).parent\n"
            + "assert sys.argv[1:] == ['--worker']\n"
            + "def gate(marker, release):\n"
            + "  tmp = root / (marker + '.tmp')\n"
            + "  tmp.write_text(str(os.getpid()))\n"
            + "  tmp.replace(root / marker)\n"
            + "  until = time.monotonic() + 12\n"
            + "  while not (root / release).exists() and time.monotonic() < until:\n"
            + "    time.sleep(0.005)\n"
            + "for line in sys.stdin:\n"
            + "  request = json.loads(line)\n"
            + "  mode = request['args'][0]\n"
            + "  if mode == 'hold':\n"
            + "    gate('started', 'release')\n"
            + "  elif mode == 'compile':\n"
            + "    gate('compile-pid', 'compile-release')\n"
            + "  elif mode == 'retry':\n"
            + "    if not (root / 'retry-first').exists():\n"
            + "      gate('retry-first', 'retry-first-release')\n"
            + "      print('bad reply', flush=True)\n"
            + "      continue\n"
            + "    gate('retry-second', 'retry-second-release')\n"
            + "  if mode == 'stop-reading':\n"
            + "    (root / 'stalled-pid').write_text(str(os.getpid()))\n"
            + "  print(json.dumps({'id': request['id'], 'exit_code': 0, 'stderr': ''}),"
            + " flush=True)\n"
            + "  if mode == 'stop-reading':\n"
            + "    time.sleep(12)\n");
    Files.setPosixFilePermissions(bin, PosixFilePermissions.fromString("rwx------"));
    return AbsPath.of(bin);
  }
}

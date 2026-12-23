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

import com.facebook.buck.core.filesystems.AbsPath;
import com.facebook.infer.annotation.Nullsafe;
import com.google.common.annotations.VisibleForTesting;
import com.google.common.collect.ImmutableList;
import java.io.BufferedReader;
import java.io.BufferedWriter;
import java.io.IOException;
import java.io.InputStream;
import java.io.InputStreamReader;
import java.io.OutputStream;
import java.io.OutputStreamWriter;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.nio.file.attribute.BasicFileAttributes;
import java.nio.file.attribute.FileTime;
import java.util.ArrayList;
import java.util.Comparator;
import java.util.List;
import java.util.Objects;
import java.util.Optional;
import java.util.Set;
import java.util.concurrent.ConcurrentHashMap;
import java.util.concurrent.ConcurrentLinkedDeque;
import java.util.concurrent.ExecutionException;
import java.util.concurrent.ExecutorService;
import java.util.concurrent.Executors;
import java.util.concurrent.Future;
import java.util.concurrent.RejectedExecutionException;
import java.util.concurrent.ScheduledExecutorService;
import java.util.concurrent.Semaphore;
import java.util.concurrent.SynchronousQueue;
import java.util.concurrent.ThreadFactory;
import java.util.concurrent.ThreadPoolExecutor;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.TimeoutException;
import java.util.concurrent.atomic.AtomicBoolean;
import java.util.concurrent.atomic.AtomicInteger;
import java.util.concurrent.atomic.AtomicLong;
import java.util.concurrent.atomic.AtomicReference;
import java.util.function.LongSupplier;
import org.jspecify.annotations.Nullable;

/**
 * Thread-safe persistent subprocess pool for {@code rokoko-kosabi --worker} inside long-lived
 * {@code kotlincd} JVMs.
 *
 * <p>Wire protocol (UTF-8 NDJSON over stdio):
 *
 * <ul>
 *   <li>Request: {@code {"id":<long>,"args":["arg1","arg2",...]}\n}
 *   <li>Response: {@code {"id":<long>,"exit_code":<int>,"stderr":"..."}\n}
 * </ul>
 *
 * <p>Pools and capability state are keyed by {@code (binPath, fileSize, lastModifiedMillis)}. If a
 * binary exits or fails before producing a valid JSON response on its first {@code --worker}
 * attempt, the pool caches {@code UNSUPPORTED} for that binary key and signals the caller to fall
 * back transparently to one-shot {@link ProcessBuilder} execution.
 */
@Nullsafe(Nullsafe.Mode.LOCAL)
final class RokokoKosabiWorkerPool implements AutoCloseable {
  static final String WORKER_FLAG = "--worker";
  static final int EXIT_INTERNAL_ERROR = 2;

  static final int DEFAULT_MAX_POOL_SIZE =
      Math.min(4, Math.max(1, Runtime.getRuntime().availableProcessors()));
  static final int DEFAULT_MAX_REQUESTS_PER_WORKER = 500;
  static final long DEFAULT_IDLE_TIMEOUT_MS = TimeUnit.MINUTES.toMillis(5);

  private static final long IDLE_REAP_INTERVAL_MS = TimeUnit.MINUTES.toMillis(1);
  private static final int MAX_BINARY_KEYS = 16;
  private static final int MAX_STDERR_CHARS = 8192;
  private static final long GRACEFUL_EXIT_WAIT_MS = 500L;
  private static final long FORCE_EXIT_WAIT_MS = 2_000L;

  static final RokokoKosabiWorkerPool DEFAULT =
      new RokokoKosabiWorkerPool(
          DEFAULT_MAX_POOL_SIZE, DEFAULT_MAX_REQUESTS_PER_WORKER, DEFAULT_IDLE_TIMEOUT_MS, true);

  enum Capability {
    UNKNOWN,
    SUPPORTED,
    UNSUPPORTED
  }

  static final class BinaryKey {
    final Path normalizedBinPath;
    final long fileSize;
    final long lastModifiedMillis;

    BinaryKey(Path normalizedBinPath, long fileSize, long lastModifiedMillis) {
      this.normalizedBinPath = normalizedBinPath;
      this.fileSize = fileSize;
      this.lastModifiedMillis = lastModifiedMillis;
    }

    static @Nullable BinaryKey forPath(Path binPath) {
      try {
        Path normalized = binPath.toAbsolutePath().normalize();
        BasicFileAttributes attrs = Files.readAttributes(normalized, BasicFileAttributes.class);
        @Nullable FileTime lastModified = attrs.lastModifiedTime();
        long lastModifiedMillis = lastModified != null ? lastModified.toMillis() : 0L;
        return new BinaryKey(normalized, attrs.size(), lastModifiedMillis);
      } catch (IOException e) {
        return null;
      }
    }

    @Override
    public boolean equals(@Nullable Object o) {
      if (this == o) {
        return true;
      }
      if (!(o instanceof BinaryKey)) {
        return false;
      }
      BinaryKey other = (BinaryKey) o;
      return fileSize == other.fileSize
          && lastModifiedMillis == other.lastModifiedMillis
          && normalizedBinPath.equals(other.normalizedBinPath);
    }

    @Override
    public int hashCode() {
      return Objects.hash(normalizedBinPath, fileSize, lastModifiedMillis);
    }
  }

  static final class WorkerResponse {
    final long id;
    final int exitCode;
    final String stderr;

    WorkerResponse(long id, int exitCode, String stderr) {
      this.id = id;
      this.exitCode = exitCode;
      this.stderr = stderr;
    }
  }

  static final class ExecutionOutcome {
    enum Kind {
      COMPLETED,
      FALLBACK_TO_ONE_SHOT,
      TIMEOUT,
      INTERRUPTED,
      PERMIT_TIMEOUT,
      ERROR
    }

    final Kind kind;
    final int exitCode;
    final String stderr;
    final long roundTripMs;
    final String errorMessage;

    private ExecutionOutcome(
        Kind kind, int exitCode, String stderr, long roundTripMs, String errorMessage) {
      this.kind = kind;
      this.exitCode = exitCode;
      this.stderr = stderr;
      this.roundTripMs = Math.max(0L, roundTripMs);
      this.errorMessage = errorMessage;
    }

    static ExecutionOutcome completed(int exitCode, String stderr, long roundTripMs) {
      return new ExecutionOutcome(Kind.COMPLETED, exitCode, stderr, roundTripMs, "");
    }

    static ExecutionOutcome fallbackToOneShot() {
      return new ExecutionOutcome(Kind.FALLBACK_TO_ONE_SHOT, -1, "", 0L, "");
    }

    static ExecutionOutcome timeout(long roundTripMs, String message) {
      return new ExecutionOutcome(Kind.TIMEOUT, -1, "", roundTripMs, message);
    }

    static ExecutionOutcome interrupted(long roundTripMs) {
      return new ExecutionOutcome(
          Kind.INTERRUPTED, -1, "", roundTripMs, "interrupted while waiting for rokoko-kosabi");
    }

    static ExecutionOutcome permitTimeout(String message) {
      return new ExecutionOutcome(Kind.PERMIT_TIMEOUT, -1, "", 0L, message);
    }

    static ExecutionOutcome error(long roundTripMs, String message) {
      return new ExecutionOutcome(Kind.ERROR, -1, "", roundTripMs, message);
    }
  }

  private static final class PoolEntry {
    final BinaryKey key;
    final AtomicReference<Capability> capability = new AtomicReference<>(Capability.UNKNOWN);
    final AtomicBoolean evicted = new AtomicBoolean(false);
    final Semaphore permits;
    final ConcurrentLinkedDeque<WorkerProcess> idleWorkers = new ConcurrentLinkedDeque<>();
    final Set<WorkerProcess> liveWorkers = Objects.requireNonNull(ConcurrentHashMap.newKeySet());
    volatile long lastAccessNanos = System.nanoTime();

    PoolEntry(BinaryKey key, int maxPoolSize) {
      this.key = key;
      this.permits = new Semaphore(maxPoolSize, true);
    }
  }

  private static final class WorkerProcess {
    final Process process;
    final BufferedWriter stdin;
    final BufferedReader stdout;
    final StringBuilder stderrTail = new StringBuilder();
    final AtomicBoolean destroyed = new AtomicBoolean(false);
    int requestCount;
    long lastUsedNanos;

    WorkerProcess(Process process, ExecutorService ioExecutor) {
      this.process = process;
      OutputStream processStdin = Objects.requireNonNull(process.getOutputStream());
      InputStream processStdout = Objects.requireNonNull(process.getInputStream());
      this.stdin = new BufferedWriter(new OutputStreamWriter(processStdin, StandardCharsets.UTF_8));
      this.stdout =
          new BufferedReader(new InputStreamReader(processStdout, StandardCharsets.UTF_8));
      this.lastUsedNanos = System.nanoTime();
      // Continuously drain stderr so the child process can never block on a full stderr pipe.
      @Nullable InputStream errorStream = process.getErrorStream();
      if (errorStream != null) {
        ioExecutor.execute(() -> drainStderr(errorStream, stderrTail));
      }
    }

    boolean isAlive() {
      return !destroyed.get() && process.isAlive();
    }

    void clearStderrSnapshot() {
      synchronized (stderrTail) {
        stderrTail.setLength(0);
      }
    }

    String getStderrSnapshot() {
      synchronized (stderrTail) {
        return stderrTail.toString();
      }
    }

    Optional<String> exchange(String payload) throws IOException {
      stdin.write(payload);
      stdin.write('\n');
      stdin.flush();
      return Optional.ofNullable(stdout.readLine());
    }

    void destroyQuietly(boolean graceful) {
      if (!destroyed.compareAndSet(false, true)) {
        return;
      }
      try {
        if (graceful) {
          // Only idle workers or workers whose exchange finished can close stdin synchronously.
          try {
            stdin.close();
          } catch (IOException ignored) {
            // Best-effort close.
          }
          if (process.waitFor(GRACEFUL_EXIT_WAIT_MS, TimeUnit.MILLISECONDS)) {
            return;
          }
        }
      } catch (InterruptedException e) {
        Thread.currentThread().interrupt();
      }
      // Process.destroyForcibly also closes the JDK pipe streams, which can be locked by
      // a blocked exchange. Signal via the handle and let the process reaper close them.
      ProcessHandle handle = Objects.requireNonNull(process.toHandle());
      handle.destroyForcibly();
      try {
        process.waitFor(FORCE_EXIT_WAIT_MS, TimeUnit.MILLISECONDS);
      } catch (InterruptedException e) {
        Thread.currentThread().interrupt();
      }
    }

    private static void drainStderr(InputStream errorStream, StringBuilder buffer) {
      try (BufferedReader errReader =
          new BufferedReader(new InputStreamReader(errorStream, StandardCharsets.UTF_8))) {
        char[] chunk = new char[1024];
        int read;
        while ((read = errReader.read(chunk)) != -1) {
          synchronized (buffer) {
            if (buffer.length() < MAX_STDERR_CHARS) {
              int toCopy = Math.min(read, MAX_STDERR_CHARS - buffer.length());
              buffer.append(chunk, 0, toCopy);
            }
          }
        }
      } catch (IOException ignored) {
        // Stream closed when worker process exits or is destroyed.
      }
    }
  }

  private final int maxPoolSize;
  private final int maxRequestsPerWorker;
  private final long idleTimeoutNanos;
  private final int maxBinaryKeys;
  private final ConcurrentHashMap<BinaryKey, PoolEntry> pools = new ConcurrentHashMap<>();
  private final Set<WorkerProcess> allLiveWorkers =
      Objects.requireNonNull(ConcurrentHashMap.newKeySet());
  private final AtomicLong nextRequestId = new AtomicLong(0L);
  private final AtomicBoolean closed = new AtomicBoolean(false);
  private final LongSupplier nanoTime;
  private final ExecutorService ioExecutor;
  private final ScheduledExecutorService idleReaper;
  private final @Nullable Thread shutdownHook;

  @VisibleForTesting
  RokokoKosabiWorkerPool(
      int maxPoolSize, int maxRequestsPerWorker, long idleTimeoutMs, boolean registerShutdownHook) {
    this(maxPoolSize, maxRequestsPerWorker, idleTimeoutMs, MAX_BINARY_KEYS, registerShutdownHook);
  }

  @VisibleForTesting
  RokokoKosabiWorkerPool(
      int maxPoolSize,
      int maxRequestsPerWorker,
      long idleTimeoutMs,
      int maxBinaryKeys,
      boolean registerShutdownHook) {
    this(
        maxPoolSize,
        maxRequestsPerWorker,
        idleTimeoutMs,
        maxBinaryKeys,
        registerShutdownHook,
        System::nanoTime);
  }

  @VisibleForTesting
  RokokoKosabiWorkerPool(
      int maxPoolSize,
      int maxRequestsPerWorker,
      long idleTimeoutMs,
      int maxBinaryKeys,
      boolean registerShutdownHook,
      LongSupplier nanoTime) {
    this.nanoTime = nanoTime;
    this.maxPoolSize = Math.max(1, maxPoolSize);
    this.maxRequestsPerWorker = Math.max(1, maxRequestsPerWorker);
    this.idleTimeoutNanos = TimeUnit.MILLISECONDS.toNanos(Math.max(1L, idleTimeoutMs));
    this.maxBinaryKeys = Math.max(1, maxBinaryKeys);
    this.ioExecutor = createIoExecutor();
    this.idleReaper = createIdleReaper();
    long reapPeriodMs = Math.max(10L, Math.min(IDLE_REAP_INTERVAL_MS, Math.max(1L, idleTimeoutMs)));
    this.idleReaper.scheduleWithFixedDelay(
        this::reapIdleWorkers, reapPeriodMs, reapPeriodMs, TimeUnit.MILLISECONDS);
    if (registerShutdownHook) {
      Thread hook = new Thread(this::close, "rokoko-kosabi-worker-shutdown");
      try {
        Runtime.getRuntime().addShutdownHook(hook);
      } catch (IllegalStateException ignored) {
        // JVM is already shutting down.
        hook = null;
      }
      this.shutdownHook = hook;
    } else {
      this.shutdownHook = null;
    }
  }

  private static ExecutorService createIoExecutor() {
    AtomicInteger counter = new AtomicInteger(0);
    ThreadFactory factory =
        runnable -> {
          Thread t = new Thread(runnable, "rokoko-kosabi-worker-io-" + counter.incrementAndGet());
          t.setDaemon(true);
          return t;
        };
    ThreadPoolExecutor executor =
        new ThreadPoolExecutor(
            0, Integer.MAX_VALUE, 60L, TimeUnit.SECONDS, new SynchronousQueue<>(), factory);
    executor.allowCoreThreadTimeOut(true);
    return executor;
  }

  private static ScheduledExecutorService createIdleReaper() {
    ThreadFactory factory =
        runnable -> {
          Thread t = new Thread(runnable, "rokoko-kosabi-worker-reaper");
          t.setDaemon(true);
          return t;
        };
    return Executors.newSingleThreadScheduledExecutor(factory);
  }

  ExecutionOutcome execute(AbsPath rokokoKosabiBin, ImmutableList<String> args, long timeoutMs) {
    if (closed.get()) {
      return ExecutionOutcome.fallbackToOneShot();
    }
    BinaryKey key = BinaryKey.forPath(rokokoKosabiBin.getPath());
    if (key == null) {
      return ExecutionOutcome.fallbackToOneShot();
    }
    PoolEntry entry = getOrCreateEntry(key);
    entry.lastAccessNanos = System.nanoTime();
    if (entry.capability.get() == Capability.UNSUPPORTED) {
      return ExecutionOutcome.fallbackToOneShot();
    }

    long boundedTimeoutMs = Math.max(1L, timeoutMs);
    long permitStartNanos = nanoTime.getAsLong();
    boolean acquired;
    try {
      acquired = entry.permits.tryAcquire(boundedTimeoutMs, TimeUnit.MILLISECONDS);
    } catch (InterruptedException e) {
      Thread.currentThread().interrupt();
      return ExecutionOutcome.interrupted(0L);
    }
    long permitWaitMs = elapsedMs(permitStartNanos);
    if (!acquired) {
      return ExecutionOutcome.permitTimeout(
          "rokoko-kosabi worker pool saturated: permit wait timeout"
              + timeoutBudgets(permitWaitMs, boundedTimeoutMs));
    }

    try {
      if (closed.get() || entry.evicted.get() || entry.capability.get() == Capability.UNSUPPORTED) {
        return ExecutionOutcome.fallbackToOneShot();
      }
      return executeWithPermit(entry, args, boundedTimeoutMs, permitWaitMs);
    } finally {
      entry.permits.release();
    }
  }

  private ExecutionOutcome executeWithPermit(
      PoolEntry entry, ImmutableList<String> args, long compileBudgetMs, long permitWaitMs) {
    long compileBudgetNanos = TimeUnit.MILLISECONDS.toNanos(compileBudgetMs);
    long compileStartNanos = 0L;
    long compileDeadlineNanos = 0L;
    for (int attempt = 0; attempt < 2; attempt++) {
      if (closed.get() || entry.evicted.get()) {
        return ExecutionOutcome.fallbackToOneShot();
      }
      if (attempt > 0 && compileDeadlineNanos - nanoTime.getAsLong() <= 0L) {
        return compileTimeout(elapsedMs(compileStartNanos), permitWaitMs, compileBudgetMs);
      }

      WorkerProcess worker = borrowIdleWorker(entry);
      boolean wasReused = worker != null;
      if (worker == null) {
        try {
          worker = spawnWorker(entry);
        } catch (IOException e) {
          if (entry.capability.get() == Capability.UNKNOWN) {
            return ExecutionOutcome.fallbackToOneShot();
          }
          return ExecutionOutcome.error(
              0L,
              "failed to spawn rokoko-kosabi --worker: "
                  + (e.getMessage() != null ? e.getMessage() : e.getClass().getSimpleName()));
        }
      }

      worker.clearStderrSnapshot();
      if (attempt == 0) {
        // Permit contention and initial worker startup do not consume the compile budget.
        compileStartNanos = nanoTime.getAsLong();
        compileDeadlineNanos = compileStartNanos + compileBudgetNanos;
      } else if (compileDeadlineNanos - nanoTime.getAsLong() <= 0L) {
        long compileMs = elapsedMs(compileStartNanos);
        destroyWorker(entry, worker, false);
        return compileTimeout(compileMs, permitWaitMs, compileBudgetMs);
      }
      long requestId = nextRequestId.incrementAndGet();
      String payload = encodeRequest(requestId, args);

      long attemptStartNanos = attempt == 0 ? compileStartNanos : nanoTime.getAsLong();
      @Nullable String responseLine = null;
      @Nullable String failureDetail = null;
      WorkerProcess requestWorker = worker;
      Future<Optional<String>> exchange;
      try {
        exchange = ioExecutor.submit(() -> requestWorker.exchange(payload));
      } catch (RejectedExecutionException e) {
        destroyWorker(entry, worker, false);
        return ExecutionOutcome.fallbackToOneShot();
      }
      try {
        long remainingNanos = compileDeadlineNanos - nanoTime.getAsLong();
        if (remainingNanos <= 0L) {
          throw new TimeoutException();
        }
        Optional<String> reply = exchange.get(remainingNanos, TimeUnit.NANOSECONDS);
        if (compileDeadlineNanos - nanoTime.getAsLong() <= 0L) {
          throw new TimeoutException();
        }
        responseLine = reply.orElse(null);
        if (responseLine == null) {
          failureDetail = "unexpected EOF from rokoko-kosabi --worker";
        }
      } catch (TimeoutException e) {
        long compileMs = elapsedMs(compileStartNanos);
        destroyWorker(entry, worker, false);
        exchange.cancel(true);
        return compileTimeout(compileMs, permitWaitMs, compileBudgetMs);
      } catch (InterruptedException e) {
        long compileMs = elapsedMs(compileStartNanos);
        destroyWorker(entry, worker, false);
        exchange.cancel(true);
        Thread.currentThread().interrupt();
        return ExecutionOutcome.interrupted(compileMs);
      } catch (ExecutionException e) {
        Throwable cause = e.getCause() != null ? e.getCause() : e;
        failureDetail =
            "worker exchange error: "
                + cause.getClass().getSimpleName()
                + (cause.getMessage() != null ? ": " + cause.getMessage() : "");
      }

      long roundTripMs = elapsedMs(attemptStartNanos);

      @Nullable WorkerResponse parsed = null;
      if (failureDetail == null && responseLine != null) {
        parsed = parseResponse(responseLine);
        if (parsed == null) {
          failureDetail = "malformed JSON response from rokoko-kosabi --worker";
        } else if (parsed.id != requestId) {
          failureDetail =
              "mismatched worker response id: expected=" + requestId + ", actual=" + parsed.id;
          parsed = null;
        }
      }

      if (parsed == null) {
        String stderrSnapshot = worker.getStderrSnapshot();
        destroyWorker(entry, worker, false);
        if (!wasReused && entry.capability.get() == Capability.UNKNOWN) {
          entry.capability.compareAndSet(Capability.UNKNOWN, Capability.UNSUPPORTED);
          return ExecutionOutcome.fallbackToOneShot();
        }
        if (wasReused && attempt == 0 && !closed.get() && !entry.evicted.get()) {
          // The reused worker died or lost sync; respawn once and retry.
          continue;
        }
        String detail = failureDetail != null ? failureDetail : "worker protocol failure";
        String firstErr = RokokoKosabiShadowRunner.firstMeaningfulLineFromText(stderrSnapshot);
        if (!firstErr.isEmpty()) {
          detail = detail + ": " + firstErr;
        }
        return ExecutionOutcome.error(roundTripMs, detail);
      }

      entry.capability.set(Capability.SUPPORTED);
      worker.requestCount++;
      worker.lastUsedNanos = System.nanoTime();

      boolean shouldDestroy =
          parsed.exitCode == EXIT_INTERNAL_ERROR
              || worker.requestCount >= maxRequestsPerWorker
              || !worker.isAlive()
              || closed.get()
              || entry.evicted.get();
      if (shouldDestroy) {
        boolean graceful = parsed.exitCode != EXIT_INTERNAL_ERROR;
        destroyWorker(entry, worker, graceful);
      } else {
        entry.idleWorkers.addFirst(worker);
        // Re-check after parking so a concurrent eviction/close can never leave an orphan idle
        // process behind.
        if (closed.get() || entry.evicted.get()) {
          destroyIdleWorkers(entry, true);
        }
      }
      return ExecutionOutcome.completed(parsed.exitCode, parsed.stderr, roundTripMs);
    }

    return ExecutionOutcome.error(0L, "rokoko-kosabi --worker failed after retry");
  }

  private static ExecutionOutcome compileTimeout(
      long compileMs, long permitWaitMs, long compileBudgetMs) {
    return ExecutionOutcome.timeout(
        compileMs,
        "rokoko-kosabi worker compile timeout" + timeoutBudgets(permitWaitMs, compileBudgetMs));
  }

  private static String timeoutBudgets(long permitWaitMs, long compileBudgetMs) {
    return " (permit_wait_ms=" + permitWaitMs + ", compile_budget_ms=" + compileBudgetMs + ")";
  }

  private PoolEntry getOrCreateEntry(BinaryKey key) {
    PoolEntry existing = pools.get(key);
    if (existing != null) {
      return existing;
    }
    PoolEntry candidate = new PoolEntry(key, maxPoolSize);
    PoolEntry previous = pools.putIfAbsent(key, candidate);
    PoolEntry entry = previous != null ? previous : candidate;
    if (pools.size() > maxBinaryKeys) {
      evictOldestEntries();
    }
    return entry;
  }

  private void evictOldestEntries() {
    List<PoolEntry> entries = new ArrayList<>(pools.values());
    if (entries.size() <= maxBinaryKeys) {
      return;
    }
    entries.sort(Comparator.comparingLong(e -> e.lastAccessNanos));
    int toEvict = entries.size() - maxBinaryKeys;
    for (int i = 0; i < toEvict; i++) {
      PoolEntry victim = entries.get(i);
      if (pools.remove(victim.key, victim)) {
        // Mark evicted before draining idle workers; in-flight workers finish cleanly and destroy
        // themselves instead of parking back into the evicted entry.
        victim.evicted.set(true);
        destroyIdleWorkers(victim, true);
      }
    }
  }

  private @Nullable WorkerProcess borrowIdleWorker(PoolEntry entry) {
    long now = System.nanoTime();
    while (true) {
      WorkerProcess candidate = entry.idleWorkers.pollFirst();
      if (candidate == null) {
        return null;
      }
      if (!candidate.isAlive()
          || candidate.requestCount >= maxRequestsPerWorker
          || now - candidate.lastUsedNanos > idleTimeoutNanos) {
        destroyWorker(entry, candidate, true);
        continue;
      }
      return candidate;
    }
  }

  private WorkerProcess spawnWorker(PoolEntry entry) throws IOException {
    ProcessBuilder pb = new ProcessBuilder(entry.key.normalizedBinPath.toString(), WORKER_FLAG);
    pb.redirectErrorStream(false);
    Process process = pb.start();
    WorkerProcess worker;
    try {
      worker = new WorkerProcess(process, ioExecutor);
    } catch (RejectedExecutionException e) {
      process.destroyForcibly();
      throw new IOException("worker pool closed", e);
    }
    entry.liveWorkers.add(worker);
    allLiveWorkers.add(worker);
    if (closed.get() || entry.evicted.get()) {
      destroyWorker(entry, worker, false);
      throw new IOException("worker pool closed or evicted");
    }
    return worker;
  }

  private void destroyWorker(PoolEntry entry, WorkerProcess worker, boolean graceful) {
    entry.liveWorkers.remove(worker);
    allLiveWorkers.remove(worker);
    worker.destroyQuietly(graceful);
  }

  private void destroyIdleWorkers(PoolEntry entry, boolean graceful) {
    WorkerProcess idle;
    while ((idle = entry.idleWorkers.pollFirst()) != null) {
      destroyWorker(entry, idle, graceful);
    }
  }

  private void destroyAllWorkers(PoolEntry entry, boolean graceful) {
    destroyIdleWorkers(entry, graceful);
    for (WorkerProcess live : new ArrayList<>(entry.liveWorkers)) {
      destroyWorker(entry, live, false);
    }
  }

  @VisibleForTesting
  void reapIdleWorkers() {
    long now = System.nanoTime();
    for (PoolEntry entry : pools.values()) {
      List<WorkerProcess> keep = new ArrayList<>();
      WorkerProcess candidate;
      while ((candidate = entry.idleWorkers.pollFirst()) != null) {
        if (!candidate.isAlive() || now - candidate.lastUsedNanos > idleTimeoutNanos) {
          destroyWorker(entry, candidate, true);
        } else {
          keep.add(candidate);
        }
      }
      for (int i = keep.size() - 1; i >= 0; i--) {
        WorkerProcess w = keep.get(i);
        if (closed.get() || entry.evicted.get()) {
          destroyWorker(entry, w, true);
        } else {
          entry.idleWorkers.addFirst(w);
          if (closed.get() || entry.evicted.get()) {
            destroyIdleWorkers(entry, true);
          }
        }
      }
    }
  }

  @VisibleForTesting
  @Nullable Capability getCachedCapability(Path binPath) {
    BinaryKey key = BinaryKey.forPath(binPath);
    if (key == null) {
      return null;
    }
    PoolEntry entry = pools.get(key);
    return entry != null ? entry.capability.get() : null;
  }

  @VisibleForTesting
  int liveWorkerCount(Path binPath) {
    BinaryKey key = BinaryKey.forPath(binPath);
    if (key == null) {
      return 0;
    }
    PoolEntry entry = pools.get(key);
    return entry != null ? entry.liveWorkers.size() : 0;
  }

  @VisibleForTesting
  int totalLiveWorkerCount() {
    return allLiveWorkers.size();
  }

  @Override
  public void close() {
    if (!closed.compareAndSet(false, true)) {
      return;
    }
    idleReaper.shutdownNow();
    for (PoolEntry entry : pools.values()) {
      entry.evicted.set(true);
      destroyAllWorkers(entry, true);
    }
    pools.clear();
    for (WorkerProcess live : new ArrayList<>(allLiveWorkers)) {
      allLiveWorkers.remove(live);
      live.destroyQuietly(false);
    }
    ioExecutor.shutdownNow();
    if (shutdownHook != null) {
      try {
        Runtime.getRuntime().removeShutdownHook(shutdownHook);
      } catch (IllegalStateException ignored) {
        // Already executing inside JVM shutdown sequence.
      }
    }
  }

  private long elapsedMs(long startNanos) {
    return TimeUnit.NANOSECONDS.toMillis(Math.max(0L, nanoTime.getAsLong() - startNanos));
  }

  /**
   * Encodes one NDJSON request line (without trailing newline): {@code
   * {"id":<id>,"args":["arg1","arg2",...]}}.
   */
  @VisibleForTesting
  static String encodeRequest(long id, List<String> args) {
    StringBuilder sb = new StringBuilder(64 + args.size() * 32);
    sb.append("{\"id\":").append(id).append(",\"args\":[");
    for (int i = 0; i < args.size(); i++) {
      if (i > 0) {
        sb.append(',');
      }
      appendJsonString(sb, args.get(i));
    }
    sb.append("]}");
    return sb.toString();
  }

  private static void appendJsonString(StringBuilder sb, String value) {
    sb.append('"');
    for (int i = 0; i < value.length(); i++) {
      char c = value.charAt(i);
      switch (c) {
        case '"':
          sb.append("\\\"");
          break;
        case '\\':
          sb.append("\\\\");
          break;
        case '\b':
          sb.append("\\b");
          break;
        case '\f':
          sb.append("\\f");
          break;
        case '\n':
          sb.append("\\n");
          break;
        case '\r':
          sb.append("\\r");
          break;
        case '\t':
          sb.append("\\t");
          break;
        default:
          if (c < 0x20) {
            sb.append(String.format("\\u%04x", (int) c));
          } else {
            sb.append(c);
          }
          break;
      }
    }
    sb.append('"');
  }

  /**
   * Parses one NDJSON response line {@code {"id":<long>,"exit_code":<int>,"stderr":"..."}}. Returns
   * {@code null} on malformed JSON or missing required fields.
   */
  @VisibleForTesting
  static @Nullable WorkerResponse parseResponse(String line) {
    JsonResponseParser parser = new JsonResponseParser(line);
    return parser.parse();
  }

  private static final class JsonResponseParser {
    private final String src;
    private final int len;
    private int pos;

    JsonResponseParser(String src) {
      this.src = src;
      this.len = src.length();
      this.pos = 0;
    }

    @Nullable WorkerResponse parse() {
      skipWhitespace();
      if (!consume('{')) {
        return null;
      }
      @Nullable Long id = null;
      @Nullable Integer exitCode = null;
      String stderr = "";

      skipWhitespace();
      if (peek() == '}') {
        pos++;
        return null;
      }

      while (pos < len) {
        skipWhitespace();
        @Nullable String key = parseString();
        if (key == null) {
          return null;
        }
        skipWhitespace();
        if (!consume(':')) {
          return null;
        }
        skipWhitespace();
        if ("id".equals(key)) {
          id = parseLong();
          if (id == null) {
            return null;
          }
        } else if ("exit_code".equals(key)) {
          @Nullable Long code = parseLong();
          if (code == null || code < Integer.MIN_VALUE || code > Integer.MAX_VALUE) {
            return null;
          }
          exitCode = code.intValue();
        } else if ("stderr".equals(key)) {
          if (consumeLiteral("null")) {
            stderr = "";
          } else {
            @Nullable String parsedStderr = parseString();
            if (parsedStderr == null) {
              return null;
            }
            stderr = parsedStderr;
          }
        } else {
          if (!skipValue(0)) {
            return null;
          }
        }
        skipWhitespace();
        if (consume('}')) {
          skipWhitespace();
          if (pos != len || id == null || exitCode == null) {
            return null;
          }
          return new WorkerResponse(id, exitCode, stderr);
        }
        if (!consume(',')) {
          return null;
        }
      }
      return null;
    }

    private void skipWhitespace() {
      while (pos < len) {
        char c = src.charAt(pos);
        if (c == ' ' || c == '\t' || c == '\r' || c == '\n') {
          pos++;
        } else {
          break;
        }
      }
    }

    private int peek() {
      return pos < len ? src.charAt(pos) : -1;
    }

    private boolean consume(char expected) {
      if (pos < len && src.charAt(pos) == expected) {
        pos++;
        return true;
      }
      return false;
    }

    private boolean consumeLiteral(String literal) {
      if (src.startsWith(literal, pos)) {
        pos += literal.length();
        return true;
      }
      return false;
    }

    private @Nullable Long parseLong() {
      int start = pos;
      if (pos < len && src.charAt(pos) == '-') {
        pos++;
      }
      int digitsStart = pos;
      while (pos < len) {
        char c = src.charAt(pos);
        if (c >= '0' && c <= '9') {
          pos++;
        } else {
          break;
        }
      }
      if (pos == digitsStart) {
        return null;
      }
      // Reject leading zeros (e.g. 01) and non-integer numbers (e.g. 1.5, 1e2) per RFC 8259.
      if (pos - digitsStart > 1 && src.charAt(digitsStart) == '0') {
        return null;
      }
      if (pos < len) {
        char next = src.charAt(pos);
        if (next == '.' || next == 'e' || next == 'E') {
          return null;
        }
      }
      try {
        return Long.parseLong(src.substring(start, pos));
      } catch (NumberFormatException e) {
        return null;
      }
    }

    private @Nullable String parseString() {
      if (!consume('"')) {
        return null;
      }
      StringBuilder sb = new StringBuilder();
      while (pos < len) {
        char c = src.charAt(pos++);
        if (c == '"') {
          return sb.toString();
        }
        if (c < 0x20) {
          return null;
        }
        if (c != '\\') {
          sb.append(c);
          continue;
        }
        if (pos >= len) {
          return null;
        }
        char esc = src.charAt(pos++);
        switch (esc) {
          case '"':
            sb.append('"');
            break;
          case '\\':
            sb.append('\\');
            break;
          case '/':
            sb.append('/');
            break;
          case 'b':
            sb.append('\b');
            break;
          case 'f':
            sb.append('\f');
            break;
          case 'n':
            sb.append('\n');
            break;
          case 'r':
            sb.append('\r');
            break;
          case 't':
            sb.append('\t');
            break;
          case 'u':
            if (pos + 4 > len) {
              return null;
            }
            int codeUnit = parseHex4(src, pos);
            if (codeUnit < 0) {
              return null;
            }
            pos += 4;
            sb.append((char) codeUnit);
            break;
          default:
            return null;
        }
      }
      return null;
    }

    private static int parseHex4(String s, int offset) {
      int value = 0;
      for (int i = 0; i < 4; i++) {
        char c = s.charAt(offset + i);
        int digit;
        if (c >= '0' && c <= '9') {
          digit = c - '0';
        } else if (c >= 'a' && c <= 'f') {
          digit = 10 + (c - 'a');
        } else if (c >= 'A' && c <= 'F') {
          digit = 10 + (c - 'A');
        } else {
          return -1;
        }
        value = (value << 4) | digit;
      }
      return value;
    }

    private boolean skipValue(int depth) {
      if (depth > 32) {
        return false;
      }
      skipWhitespace();
      int c = peek();
      if (c < 0) {
        return false;
      }
      if (c == '"') {
        return parseString() != null;
      }
      if (c == '{') {
        pos++;
        skipWhitespace();
        if (consume('}')) {
          return true;
        }
        while (pos < len) {
          skipWhitespace();
          if (parseString() == null) {
            return false;
          }
          skipWhitespace();
          if (!consume(':') || !skipValue(depth + 1)) {
            return false;
          }
          skipWhitespace();
          if (consume('}')) {
            return true;
          }
          if (!consume(',')) {
            return false;
          }
        }
        return false;
      }
      if (c == '[') {
        pos++;
        skipWhitespace();
        if (consume(']')) {
          return true;
        }
        while (pos < len) {
          if (!skipValue(depth + 1)) {
            return false;
          }
          skipWhitespace();
          if (consume(']')) {
            return true;
          }
          if (!consume(',')) {
            return false;
          }
        }
        return false;
      }
      if (c == 't') {
        return consumeLiteral("true");
      }
      if (c == 'f') {
        return consumeLiteral("false");
      }
      if (c == 'n') {
        return consumeLiteral("null");
      }
      if (c == '-' || (c >= '0' && c <= '9')) {
        return skipNumber();
      }
      return false;
    }

    private boolean skipNumber() {
      if (pos < len && src.charAt(pos) == '-') {
        pos++;
      }
      int digits = 0;
      while (pos < len && src.charAt(pos) >= '0' && src.charAt(pos) <= '9') {
        pos++;
        digits++;
      }
      if (digits == 0) {
        return false;
      }
      if (pos < len && src.charAt(pos) == '.') {
        pos++;
        int fracDigits = 0;
        while (pos < len && src.charAt(pos) >= '0' && src.charAt(pos) <= '9') {
          pos++;
          fracDigits++;
        }
        if (fracDigits == 0) {
          return false;
        }
      }
      if (pos < len && (src.charAt(pos) == 'e' || src.charAt(pos) == 'E')) {
        pos++;
        if (pos < len && (src.charAt(pos) == '+' || src.charAt(pos) == '-')) {
          pos++;
        }
        int expDigits = 0;
        while (pos < len && src.charAt(pos) >= '0' && src.charAt(pos) <= '9') {
          pos++;
          expDigits++;
        }
        if (expDigits == 0) {
          return false;
        }
      }
      return true;
    }
  }
}

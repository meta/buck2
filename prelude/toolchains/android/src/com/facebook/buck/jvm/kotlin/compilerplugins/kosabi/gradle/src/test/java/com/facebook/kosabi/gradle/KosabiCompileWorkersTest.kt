/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

package com.facebook.kosabi.gradle

import java.io.ByteArrayInputStream
import java.io.ByteArrayOutputStream
import java.io.DataInputStream
import java.io.DataOutputStream
import java.io.File
import java.net.StandardProtocolFamily
import java.net.UnixDomainSocketAddress
import java.nio.ByteBuffer
import java.nio.channels.SocketChannel
import java.nio.file.Files
import java.nio.file.Path
import java.nio.file.attribute.PosixFilePermissions
import java.util.concurrent.CompletableFuture
import java.util.concurrent.TimeUnit
import javax.tools.ToolProvider
import org.gradle.api.GradleException
import org.junit.jupiter.api.Assertions.assertEquals
import org.junit.jupiter.api.Assertions.assertFalse
import org.junit.jupiter.api.Assertions.assertNotEquals
import org.junit.jupiter.api.Assertions.assertThrows
import org.junit.jupiter.api.Assertions.assertTrue
import org.junit.jupiter.api.Assumptions.assumeTrue
import org.junit.jupiter.api.Test
import org.junit.jupiter.api.io.TempDir

class KosabiCompileWorkersTest {
  @TempDir lateinit var tmpDir: Path

  @Test
  fun serverFlagsBoundCodeCacheAndParallelGcThreads() {
    val cmd = KosabiCompileWorkers.pool(1, "256m").command
    assertTrue(
        cmd.contains("-XX:ReservedCodeCacheSize=768m"),
        "missing ReservedCodeCacheSize: $cmd",
    )
    assertTrue(cmd.contains("-XX:ParallelGCThreads=8"), "missing ParallelGCThreads: $cmd")
  }

  @Test
  fun protocolCarriesStringsLongerThanWriteUtfAllows() {
    val long = "x".repeat(200_000)
    val bytes = ByteArrayOutputStream()
    CompileProtocol.writeRequest(
        DataOutputStream(bytes),
        CompileProtocol.Request("kotlinc", listOf("/a.jar", "/b é.jar"), listOf("-cp", long), 42L),
    )
    val r = CompileProtocol.readRequest(DataInputStream(ByteArrayInputStream(bytes.toByteArray())))
    assertEquals("kotlinc", r.tool)
    assertEquals(listOf("/a.jar", "/b é.jar"), r.compilerClasspath)
    assertEquals(listOf("-cp", long), r.args)
    assertEquals(42L, r.clientPid)
  }

  @Test
  fun refusesARequestWithoutTheMagic() {
    val input = DataInputStream(ByteArrayInputStream(byteArrayOf(0, 0, 0, 1)))
    assertThrows(IllegalStateException::class.java) { CompileProtocol.readRequest(input) }
  }

  @Test
  fun defaultSlotsLeaveHalfTheMachineToTheRest() {
    val g = 1L shl 30
    assertEquals(1, KosabiWorkerHeap.defaultSlots(16, 8 * g))
    assertEquals(4, KosabiWorkerHeap.defaultSlots(16, 64 * g))
    assertEquals(19, KosabiWorkerHeap.defaultSlots(176, 313 * g))
    assertEquals(2, KosabiWorkerHeap.defaultSlots(2, 313 * g))
  }

  @Test
  fun refusesAPoolDirectoryOthersCanEnter() {
    assumeTrue(Files.getFileStore(tmpDir).supportsFileAttributeView("posix"))
    val open = tmpDir.resolve("kosabi-open")
    Files.createDirectory(open)
    Files.setPosixFilePermissions(open, PosixFilePermissions.fromString("rwxr-xr-x"))
    assertThrows(GradleException::class.java) {
      KosabiCompileWorkers.ensurePrivate(open.resolve("pool"))
    }
  }

  @Test
  fun refusesAPoolDirectoryBehindASymbolicLink() {
    assumeTrue(Files.getFileStore(tmpDir).supportsFileAttributeView("posix"))
    // A private directory of this user, reached through a link that another user could redirect.
    val target = tmpDir.resolve("target")
    Files.createDirectory(target)
    Files.setPosixFilePermissions(target, PosixFilePermissions.fromString("rwx------"))
    val link = Files.createSymbolicLink(tmpDir.resolve("kosabi-link"), target)
    val e =
        assertThrows(GradleException::class.java) {
          KosabiCompileWorkers.ensurePrivate(link.resolve("pool"))
        }
    assertTrue(e.message!!.contains("a symbolic link"), e.message)
  }

  @Test
  fun createsThePoolDirectoryPrivate() {
    assumeTrue(Files.getFileStore(tmpDir).supportsFileAttributeView("posix"))
    val pool = tmpDir.resolve("kosabi-u").resolve("pool")
    KosabiCompileWorkers.ensurePrivate(pool)
    for (d in listOf(pool.parent, pool)) {
      assertEquals("rwx------", PosixFilePermissions.toString(Files.getPosixFilePermissions(d)))
    }
  }

  /** A stand-in for kotlinc: prints its arguments and exits with their count. */
  private fun fakeCompiler(): File {
    val src = tmpDir.resolve("src/org/jetbrains/kotlin/cli/jvm/K2JVMCompiler.java")
    Files.createDirectories(src.parent)
    Files.writeString(
        src,
        """
        package org.jetbrains.kotlin.cli.jvm;
        public class K2JVMCompiler {
          public static class Exit {
            private final int code;
            Exit(int code) { this.code = code; }
            public int getCode() { return code; }
          }
          public Exit exec(java.io.PrintStream err, String[] args) {
            err.print(String.join(",", args));
            if (args.length > 0 && args[0].equals("throw")) throw new IllegalStateException("boom");
            if (args.length > 0 && args[0].equals("halt")) Runtime.getRuntime().halt(9);
            if (args.length > 0 && args[0].equals("sleep")) {
              try { Thread.sleep(3000); } catch (InterruptedException e) { throw new RuntimeException(e); }
            }
            return new Exit(args.length);
          }
        }
        """
            .trimIndent(),
    )
    val out = tmpDir.resolve("compiler").toFile()
    out.mkdirs()
    val javac = checkNotNull(ToolProvider.getSystemJavaCompiler())
    assertEquals(0, javac.run(null, null, null, "-d", out.path, src.toString()))
    return out
  }

  @Test
  fun aServerStaysWarmAcrossRequestsAndIsStartedOnDemand() {
    assumeTrue(Files.getFileStore(tmpDir).supportsFileAttributeView("posix"))
    val compiler = listOf(fakeCompiler())
    val dir = tmpDir.resolve("kosabi-u").resolve("pool")
    val pool = KosabiCompileWorkers.Pool(dir, 1, KosabiCompileWorkers.pool(1, "256m").command)
    try {
      val first = KosabiCompileWorkers.run(pool, compiler, listOf("a", "b"))
      assertEquals(2, first.code)
      assertEquals("a,b", first.log)
      assertTrue(first.fresh)
      assertNotEquals(ProcessHandle.current().pid(), first.pid)
      // The next request, as from a later build, finds the same JVM and the same loader.
      val second = KosabiCompileWorkers.run(pool, compiler, listOf("c"))
      assertEquals(1, second.code)
      assertFalse(second.fresh)
      assertEquals(first.pid, second.pid)
      // A failure inside the compiler comes back as a log, and the server keeps serving.
      val thrown = KosabiCompileWorkers.run(pool, compiler, listOf("throw"))
      assertEquals(CompileProtocol.NOT_RUN, thrown.code)
      assertTrue(thrown.log.contains("boom"), thrown.log)
      assertEquals(first.pid, KosabiCompileWorkers.run(pool, compiler, emptyList()).pid)
      // javac runs in the same server, from its own JDK.
      val java = tmpDir.resolve("j/J.java")
      Files.createDirectories(java.parent)
      Files.writeString(java, "class J {}")
      val out = tmpDir.resolve("j/out")
      val javac = KosabiCompileWorkers.javac(pool, listOf("-d", out.toString(), java.toString()))
      assertEquals(0, javac.code, javac.log)
      assertEquals(first.pid, javac.pid)
      assertTrue(Files.exists(out.resolve("J.class")))
    } finally {
      // Removing the socket file stops the server.
      Files.deleteIfExists(dir.resolve("0.sock"))
    }
  }

  @Test
  fun aDeadServerIsReplaced() {
    assumeTrue(Files.getFileStore(tmpDir).supportsFileAttributeView("posix"))
    val compiler = listOf(fakeCompiler())
    val dir = tmpDir.resolve("kosabi-u").resolve("pool")
    val pool = KosabiCompileWorkers.Pool(dir, 1, KosabiCompileWorkers.pool(1, "256m").command)
    try {
      val first = KosabiCompileWorkers.run(pool, compiler, listOf("a"))
      val handle = ProcessHandle.of(first.pid).orElseThrow()
      handle.destroyForcibly()
      handle.onExit().get()
      // Its socket file stays behind; the next request starts a new server in its place.
      val second = KosabiCompileWorkers.run(pool, compiler, listOf("b"))
      assertEquals(1, second.code)
      assertTrue(second.fresh)
      assertNotEquals(first.pid, second.pid)
    } finally {
      Files.deleteIfExists(dir.resolve("0.sock"))
    }
  }

  private fun workerPool(): KosabiCompileWorkers.Pool =
      KosabiCompileWorkers.Pool(
          tmpDir.resolve("kosabi-u").resolve("pool"),
          1,
          KosabiCompileWorkers.pool(1, "256m").command,
      )

  private fun request(args: List<String>, compiler: List<File>, clientPid: Long) =
      CompileProtocol.Request("kotlinc", compiler.map { it.absolutePath }, args, clientPid)

  @Test
  fun aServerExitsOnceEveryClientItServedIsGone() {
    assumeTrue(Files.getFileStore(tmpDir).supportsFileAttributeView("posix"))
    val compiler = listOf(fakeCompiler())
    val pool = workerPool()
    // Two short-lived processes stand in for two Gradle daemons that share the pool.
    val first = ProcessBuilder("sleep", "120").start()
    val second = ProcessBuilder("sleep", "120").start()
    try {
      val served = KosabiCompileWorkers.run(pool, request(listOf("a"), compiler, first.pid()))
      assertEquals(1, served.code)
      assertEquals(
          served.pid,
          KosabiCompileWorkers.run(pool, request(listOf("b"), compiler, second.pid())).pid,
      )
      val server = ProcessHandle.of(served.pid).orElseThrow()
      first.destroyForcibly().waitFor()
      Thread.sleep(3_000)
      assertTrue(server.isAlive, "a server must serve while one of its clients lives")
      second.destroyForcibly().waitFor()
      val gone = System.nanoTime()
      server.onExit().get(10, TimeUnit.SECONDS)
      val seconds = (System.nanoTime() - gone) / 1e9
      assertTrue(seconds < 5, "the server exited $seconds s after its last client")
      assertFalse(Files.exists(pool.dir.resolve("0.sock")))
    } finally {
      first.destroyForcibly()
      second.destroyForcibly()
      Files.deleteIfExists(pool.dir.resolve("0.sock"))
    }
  }

  @Test
  fun aServerWhoseStarterDiesBeforeAnyRequestExits() {
    assumeTrue(Files.getFileStore(tmpDir).supportsFileAttributeView("posix"))
    val pool = workerPool()
    KosabiCompileWorkers.ensurePrivate(pool.dir)
    val socket = pool.dir.resolve("0.sock")
    val starter = ProcessBuilder("sleep", "120").start()
    val server = ProcessBuilder(
        pool.command +
            listOf(socket.toString(), "${KosabiCompileWorkers.IDLE_MILLIS}", "${starter.pid()}"),
    )
        .inheritIO()
        .start()
    try {
      val deadline = System.nanoTime() + 30_000_000_000L
      while (!Files.exists(socket) && System.nanoTime() < deadline) Thread.sleep(20)
      assertTrue(Files.exists(socket))
      starter.destroyForcibly().waitFor()
      assertTrue(server.waitFor(5, TimeUnit.SECONDS), "the server outlived its starter")
    } finally {
      starter.destroyForcibly()
      server.destroyForcibly()
    }
  }

  @Test
  fun theSocketIsForItsOwnerOnly() {
    assumeTrue(Files.getFileStore(tmpDir).supportsFileAttributeView("posix"))
    // Linux and macOS JDKs read the peer's user; the server closes connections of other users.
    assertTrue(KosabiCompileServer.peerCredentials)
    val compiler = listOf(fakeCompiler())
    val pool = workerPool()
    try {
      KosabiCompileWorkers.run(pool, compiler, listOf("a"))
      val socket = pool.dir.resolve("0.sock")
      assertEquals(
          "rw-------",
          PosixFilePermissions.toString(Files.getPosixFilePermissions(socket)),
      )
    } finally {
      Files.deleteIfExists(pool.dir.resolve("0.sock"))
    }
  }

  @Test
  fun aServerOutlivesAClientThatHangsUpMidRequest() {
    assumeTrue(Files.getFileStore(tmpDir).supportsFileAttributeView("posix"))
    val compiler = listOf(fakeCompiler())
    val pool = workerPool()
    try {
      val first = KosabiCompileWorkers.run(pool, compiler, listOf("a"))
      SocketChannel.open(StandardProtocolFamily.UNIX).use {
        it.connect(UnixDomainSocketAddress.of(pool.dir.resolve("0.sock")))
        it.write(ByteBuffer.wrap(byteArrayOf(0x4b, 0x53)))
      }
      val next = KosabiCompileWorkers.run(pool, compiler, listOf("b", "c"))
      assertEquals(2, next.code)
      assertEquals(first.pid, next.pid)
    } finally {
      Files.deleteIfExists(pool.dir.resolve("0.sock"))
    }
  }

  @Test
  fun aServerFinishesTheRequestInFlightBeforeItExits() {
    assumeTrue(Files.getFileStore(tmpDir).supportsFileAttributeView("posix"))
    val compiler = listOf(fakeCompiler())
    val pool = workerPool()
    val socket = pool.dir.resolve("0.sock")
    try {
      val server = KosabiCompileWorkers.run(pool, compiler, listOf("a")).pid
      val slow = CompletableFuture.supplyAsync {
        KosabiCompileWorkers.run(pool, compiler, listOf("sleep", "x"))
      }
      Thread.sleep(1_000)
      // An exit reason (here the socket file is gone) while a request runs waits for its response.
      Files.delete(socket)
      val r = slow.get(30, TimeUnit.SECONDS)
      assertEquals(2, r.code)
      assertEquals(server, r.pid)
      ProcessHandle.of(server).ifPresent { it.onExit().get(10, TimeUnit.SECONDS) }
    } finally {
      Files.deleteIfExists(socket)
    }
  }

  @Test
  fun aServerThatDiesInARequestFailsIt() {
    assumeTrue(Files.getFileStore(tmpDir).supportsFileAttributeView("posix"))
    val compiler = listOf(fakeCompiler())
    val pool = workerPool()
    try {
      val e =
          assertThrows(GradleException::class.java) {
            KosabiCompileWorkers.run(pool, compiler, listOf("halt"))
          }
      assertTrue(e.message!!.contains("compile worker 0"), e.message)
    } finally {
      Files.deleteIfExists(pool.dir.resolve("0.sock"))
    }
  }

  @Test
  fun aServerThatExitsAtStartFailsTheRequest() {
    assumeTrue(Files.getFileStore(tmpDir).supportsFileAttributeView("posix"))
    val pool =
        KosabiCompileWorkers.Pool(
            tmpDir.resolve("kosabi-u").resolve("pool"),
            1,
            listOf("sh", "-c", "exit 3"),
        )
    val e =
        assertThrows(GradleException::class.java) {
          KosabiCompileWorkers.run(pool, emptyList(), emptyList())
        }
    assertTrue(e.message!!.contains("exited with 3 at start"), e.message)
  }

  @Test
  fun aServerStuckAtStartFailsTheRequest() {
    assumeTrue(Files.getFileStore(tmpDir).supportsFileAttributeView("posix"))
    val pool =
        KosabiCompileWorkers.Pool(
            tmpDir.resolve("kosabi-u").resolve("pool"),
            1,
            listOf("sh", "-c", "exec sleep 600"),
            startMillis = 2_000,
        )
    val e =
        assertThrows(GradleException::class.java) {
          KosabiCompileWorkers.run(pool, emptyList(), emptyList())
        }
    assertTrue(e.message!!.contains("did not start in 2 s"), e.message)
  }
}

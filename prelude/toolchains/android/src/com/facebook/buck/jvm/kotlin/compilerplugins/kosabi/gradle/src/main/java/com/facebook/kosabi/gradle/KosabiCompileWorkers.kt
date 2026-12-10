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

import java.io.DataInputStream
import java.io.DataOutputStream
import java.io.File
import java.io.IOException
import java.net.StandardProtocolFamily
import java.net.UnixDomainSocketAddress
import java.nio.channels.Channels
import java.nio.channels.FileChannel
import java.nio.channels.FileLock
import java.nio.channels.OverlappingFileLockException
import java.nio.channels.SocketChannel
import java.nio.file.FileSystems
import java.nio.file.Files
import java.nio.file.LinkOption
import java.nio.file.Path
import java.nio.file.StandardOpenOption
import java.nio.file.attribute.PosixFileAttributes
import java.nio.file.attribute.PosixFilePermissions
import java.security.MessageDigest
import org.gradle.api.GradleException

/**
 * The client side of `kosabi.isolation=worker`: runs one kotlinc or javac call in one of
 * [Pool.slots] long-lived [KosabiCompileServer] JVMs, starting the slot's server when none answers.
 * The servers outlive the build and the Gradle daemon, so later builds find their compilers loaded
 * and JIT- compiled. A pool is one private directory per user under the temporary directory, named
 * by everything that shapes a server (its java, heap, flags and classpath), so a changed plugin jar
 * or heap starts a new pool and the old one exits when idle. Its sockets accept only the user who
 * owns the directory: the directory must be `rwx------`.
 */
internal object KosabiCompileWorkers {
  /** An idle server exits after this long, as the Kotlin daemon does. */
  const val IDLE_MILLIS: Long = 2L * 60 * 60 * 1000

  internal const val START_MILLIS: Long = 60_000

  /** The flags of every server JVM, as Gradle's worker processes had them. */
  internal val SERVER_FLAGS = listOf(
      "-XX:CompressedClassSpaceSize=1g",
      "-XX:ReservedCodeCacheSize=768m",
      "-XX:+UseParallelGC",
      "-XX:ParallelGCThreads=8",
      "-Dkotlin.environment.keepalive=true",
  )

  class Pool(
      val dir: Path,
      val slots: Int,
      val command: List<String>,
      val startMillis: Long = START_MILLIS,
  )

  /**
   * The pool for [slots] servers of [heap] (an `-Xmx` value) on this JVM's java. Fails where the
   * servers could not check who connects to them.
   */
  fun pool(slots: Int, heap: String): Pool {
    if (!KosabiCompileServer.peerCredentials) {
      throw GradleException(
          "kosabi: kosabi.isolation=worker needs the user of each socket peer, and " +
              "${KosabiCompileServer.NO_PEER_CREDENTIALS} (${System.getProperty("os.name")}, " +
              "Java ${System.getProperty("java.version")}): set kosabi.isolation=daemon",
      )
    }
    val java = Path.of(System.getProperty("java.home"), "bin", "java").toString()
    val classpath =
        listOf(KosabiCompileServer::class.java, Unit::class.java)
            .map { File(it.protectionDomain.codeSource.location.toURI()) }
            .distinct()
    val command =
        listOf(java, "-Xmx$heap") +
            SERVER_FLAGS +
            listOf(
                "-cp",
                classpath.joinToString(File.pathSeparator),
                KosabiCompileServer::class.java.name,
            )
    val key =
        (command + classpath.map { "${it.length()}:${it.lastModified()}" } + "protocol=3")
            .joinToString("\u0000")
    val user = System.getProperty("user.name").replace(Regex("[^A-Za-z0-9._-]"), "_")
    val dir = Path.of(System.getProperty("java.io.tmpdir"), "kosabi-$user", sha(key).take(16))
    return Pool(dir, slots, command)
  }

  /** Runs kotlinc with [args] from [compilerClasspath] in a free slot of [pool]. */
  fun run(
      pool: Pool,
      compilerClasspath: List<File>,
      args: List<String>,
  ): CompileProtocol.Response = run(
      pool,
      CompileProtocol.Request(
          "kotlinc",
          compilerClasspath.map { it.absolutePath },
          args,
          ProcessHandle.current().pid(),
      ),
  )

  /** Runs the servers' javac with [args] in a free slot of [pool]. */
  fun javac(pool: Pool, args: List<String>): CompileProtocol.Response =
      run(pool, CompileProtocol.Request("javac", emptyList(), args, ProcessHandle.current().pid()))

  internal fun run(pool: Pool, request: CompileProtocol.Request): CompileProtocol.Response {
    ensurePrivate(pool.dir)
    while (true) {
      for (slot in 0 until pool.slots) {
        val channel =
            FileChannel.open(
                pool.dir.resolve("$slot.lock"),
                StandardOpenOption.CREATE,
                StandardOpenOption.WRITE,
            )
        val lock: FileLock? =
            try {
              channel.tryLock()
            } catch (e: OverlappingFileLockException) {
              null
            }
        if (lock == null) {
          channel.close()
          continue
        }
        try {
          return send(pool, slot, request)
        } finally {
          lock.release()
          channel.close()
        }
      }
      // Every slot busy: another build shares the pool. The build service bounds this build.
      Thread.sleep(25)
    }
  }

  private fun send(
      pool: Pool,
      slot: Int,
      request: CompileProtocol.Request,
  ): CompileProtocol.Response {
    val socket = pool.dir.resolve("$slot.sock")
    val channel = connect(socket) ?: start(pool, slot, socket, request.clientPid)
    channel.use {
      try {
        CompileProtocol.writeRequest(
            DataOutputStream(Channels.newOutputStream(it).buffered()),
            request,
        )
        return CompileProtocol.readResponse(DataInputStream(Channels.newInputStream(it).buffered()))
      } catch (e: IOException) {
        throw GradleException(
            "kosabi: compile worker $slot of ${pool.dir} failed: ${e.message}${logTail(pool, slot)}",
            e,
        )
      }
    }
  }

  private fun connect(socket: Path): SocketChannel? {
    if (!Files.exists(socket)) return null
    val channel = SocketChannel.open(StandardProtocolFamily.UNIX)
    return try {
      channel.connect(UnixDomainSocketAddress.of(socket))
      channel
    } catch (e: IOException) {
      channel.close()
      // A server that died leaves its socket file: the new server replaces it.
      null
    }
  }

  private fun start(pool: Pool, slot: Int, socket: Path, clientPid: Long): SocketChannel {
    val log = pool.dir.resolve("$slot.log").toFile()
    val process = ProcessBuilder(
        pool.command + listOf(socket.toString(), IDLE_MILLIS.toString(), "$clientPid"),
    )
        .redirectErrorStream(true)
        .redirectOutput(ProcessBuilder.Redirect.appendTo(log))
        .redirectInput(ProcessBuilder.Redirect.from(File(nullDevice())))
        .start()
    val deadline = System.nanoTime() + pool.startMillis * 1_000_000
    while (System.nanoTime() < deadline) {
      connect(socket)?.let {
        return it
      }
      if (!process.isAlive) {
        throw GradleException(
            "kosabi: compile worker $slot exited with ${process.exitValue()} at start" +
                logTail(pool, slot),
        )
      }
      Thread.sleep(20)
    }
    process.destroyForcibly()
    throw GradleException(
        "kosabi: compile worker $slot did not start in ${pool.startMillis / 1000} s" +
            logTail(pool, slot),
    )
  }

  private fun nullDevice(): String =
      if (System.getProperty("os.name").startsWith("Windows")) "NUL" else "/dev/null"

  private fun logTail(pool: Pool, slot: Int): String {
    val log = pool.dir.resolve("$slot.log")
    if (!Files.exists(log)) return ""
    val text = Files.readString(log)
    return "\n" + log + ":\n" + text.takeLast(4000)
  }

  /**
   * Creates [dir] and its parent `rwx------`, and refuses either when another user can enter it or
   * when it is not a directory itself (a symbolic link, which another user may own or redirect).
   */
  internal fun ensurePrivate(dir: Path) {
    if (!FileSystems.getDefault().supportedFileAttributeViews().contains("posix")) {
      Files.createDirectories(dir)
      return
    }
    val mode = PosixFilePermissions.fromString("rwx------")
    val user = System.getProperty("user.name")
    for (d in listOf(dir.parent, dir)) {
      if (!Files.exists(d, LinkOption.NOFOLLOW_LINKS)) {
        try {
          Files.createDirectory(d, PosixFilePermissions.asFileAttribute(mode))
        } catch (e: java.nio.file.FileAlreadyExistsException) {
          // Created by a concurrent build: checked below.
        }
      }
      val a = Files.readAttributes(d, PosixFileAttributes::class.java, LinkOption.NOFOLLOW_LINKS)
      if (!a.isDirectory || a.permissions() != mode || a.owner().name != user) {
        val kind =
            if (a.isSymbolicLink) "a symbolic link"
            else if (a.isDirectory) "a directory" else "a file"
        throw GradleException(
            "kosabi: $d must be a directory of $user with mode rwx------ (it is $kind of " +
                "${a.owner().name}, ${PosixFilePermissions.toString(a.permissions())}): remove it",
        )
      }
    }
  }

  private fun sha(s: String): String =
      MessageDigest.getInstance("SHA-256").digest(s.toByteArray()).joinToString("") {
        "%02x".format(it)
      }
}

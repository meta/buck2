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

import java.io.ByteArrayOutputStream
import java.io.DataInputStream
import java.io.DataOutputStream
import java.io.File
import java.io.IOException
import java.io.PrintStream
import java.io.PrintWriter
import java.io.StringWriter
import java.net.StandardProtocolFamily
import java.net.UnixDomainSocketAddress
import java.nio.channels.Channels
import java.nio.channels.ServerSocketChannel
import java.nio.channels.SocketChannel
import java.nio.charset.StandardCharsets
import java.nio.file.Files
import java.nio.file.Path
import java.nio.file.attribute.PosixFilePermissions
import javax.tools.ToolProvider
import jdk.net.ExtendedSocketOptions

/** Runs kotlinc from a compiler classloader, as K2JVMCompiler's `exec`; returns its exit code. */
internal object Kotlinc {
  @Throws(ReflectiveOperationException::class)
  fun exec(loader: ClassLoader, err: PrintStream, args: List<String>): Int {
    val k2 = Class.forName("org.jetbrains.kotlin.cli.jvm.K2JVMCompiler", true, loader)
    val compiler = k2.getDeclaredConstructor().newInstance()
    val exec = k2.getMethod("exec", PrintStream::class.java, Array<String>::class.java)
    val exit = exec.invoke(compiler, err, args.toTypedArray())
    return exit.javaClass.getMethod("getCode").invoke(exit) as Int
  }
}

/**
 * The wire format between [KosabiCompileWorkers] and [KosabiCompileServer]: one request and one
 * response per connection. Strings are length-prefixed UTF-8, so a kotlinc argument (a classpath)
 * may exceed the 64 KiB limit of `writeUTF`.
 */
internal object CompileProtocol {
  const val MAGIC = 0x4b534233 // "KSB3"

  /** The exit code that stands for "kotlinc did not run": the log then holds the reason. */
  const val NOT_RUN = -1

  /**
   * [tool] is "kotlinc", from [compilerClasspath], or "javac", the server JDK's own. [clientPid] is
   * the process that sends the request: the server exits when every client it served is gone.
   */
  class Request(
      val tool: String,
      val compilerClasspath: List<String>,
      val args: List<String>,
      val clientPid: Long,
  )

  class Response(
      val code: Int,
      val log: String,
      val fresh: Boolean,
      val loaders: Int,
      val pid: Long,
  )

  fun writeRequest(out: DataOutputStream, r: Request) {
    out.writeInt(MAGIC)
    writeString(out, r.tool)
    writeList(out, r.compilerClasspath)
    writeList(out, r.args)
    out.writeLong(r.clientPid)
    out.flush()
  }

  fun readRequest(input: DataInputStream): Request {
    val magic = input.readInt()
    if (magic != MAGIC) throw IllegalStateException("not a Kosabi compile request: $magic")
    return Request(readString(input), readList(input), readList(input), input.readLong())
  }

  fun writeResponse(out: DataOutputStream, r: Response) {
    out.writeInt(MAGIC)
    out.writeInt(r.code)
    writeString(out, r.log)
    out.writeBoolean(r.fresh)
    out.writeInt(r.loaders)
    out.writeLong(r.pid)
    out.flush()
  }

  fun readResponse(input: DataInputStream): Response {
    val magic = input.readInt()
    if (magic != MAGIC) throw IllegalStateException("not a Kosabi compile response: $magic")
    return Response(
        input.readInt(),
        readString(input),
        input.readBoolean(),
        input.readInt(),
        input.readLong(),
    )
  }

  private fun writeList(out: DataOutputStream, list: List<String>) {
    out.writeInt(list.size)
    for (s in list) writeString(out, s)
  }

  private fun readList(input: DataInputStream): List<String> =
      List(input.readInt()) {
        readString(input)
      }

  private fun writeString(out: DataOutputStream, s: String) {
    val bytes = s.toByteArray(StandardCharsets.UTF_8)
    out.writeInt(bytes.size)
    out.write(bytes)
  }

  private fun readString(input: DataInputStream): String {
    val bytes = ByteArray(input.readInt())
    input.readFully(bytes)
    return String(bytes, StandardCharsets.UTF_8)
  }
}

/**
 * The JVM of one `kosabi.isolation=worker` slot: it serves kotlinc and javac runs on a Unix-domain
 * socket, one at a time; kotlinc from a [CompilerLoaders] loader that stays warm for the life of
 * the process. Gradle's own worker processes cannot do this: Gradle stops every `processIsolation`
 * worker at the end of each build. The socket file is `rw-------`, and the server closes every
 * connection from another user (`SO_PEERCRED`). The server exits after `idleMillis` without a
 * request, when its socket file is gone, or when every client process it served (and the one that
 * started it) has exited. Arguments: the socket path, `idleMillis` and the starting client's pid.
 */
object KosabiCompileServer {
  /** Whether this JVM reads the user of a Unix-domain peer (`SO_PEERCRED`): the servers need it. */
  internal val peerCredentials: Boolean by lazy {
    try {
      SocketChannel.open(StandardProtocolFamily.UNIX).use {
        it.supportedOptions().contains(ExtendedSocketOptions.SO_PEERCRED)
      }
    } catch (e: UnsupportedOperationException) {
      false
    } catch (e: IOException) {
      false
    }
  }

  internal const val NO_PEER_CREDENTIALS =
      "this JVM cannot read the user of a Unix-domain socket peer (SO_PEERCRED)"

  @JvmStatic
  fun main(args: Array<String>) {
    val socket = Path.of(args[0])
    val idleNanos = args[1].toLong() * 1_000_000
    val state = State(System.nanoTime(), args[2].toLong())
    if (!peerCredentials) {
      System.err.println("kosabi: $NO_PEER_CREDENTIALS")
      Runtime.getRuntime().halt(2)
    }
    val server = ServerSocketChannel.open(StandardProtocolFamily.UNIX)
    Files.deleteIfExists(socket)
    server.bind(UnixDomainSocketAddress.of(socket))
    if (Files.getFileStore(socket.parent).supportsFileAttributeView("posix")) {
      Files.setPosixFilePermissions(socket, PosixFilePermissions.fromString("rw-------"))
    }
    val owner = Files.getOwner(socket).name
    val watchdog = Thread {
      while (true) {
        Thread.sleep(1_000)
        val stop =
            synchronized(state) {
              !state.busy &&
                  (System.nanoTime() - state.since > idleNanos ||
                      state.clientsGone() ||
                      !Files.exists(socket))
            }
        if (stop) {
          // Without the file no client can connect; one that connected before is in the backlog,
          // and the accept loop takes it (busy) within the grace period, so it is served.
          Files.deleteIfExists(socket)
          Thread.sleep(500)
          synchronized(state) { if (!state.busy) Runtime.getRuntime().halt(0) }
        }
      }
    }
    watchdog.isDaemon = true
    watchdog.start()
    try {
      while (true) {
        server.accept().use { channel ->
          if (peerUser(channel) != owner) return@use
          synchronized(state) {
            state.busy = true
            state.reading = true
          }
          try {
            serve(channel, state)
          } catch (e: Exception) {
            // The client closed the connection or sent no request: it gets no response.
          } finally {
            synchronized(state) {
              state.busy = false
              state.reading = false
              state.since = System.nanoTime()
            }
          }
        }
      }
    } finally {
      // A server that stops accepting exits, so that no client waits on its socket.
      Files.deleteIfExists(socket)
      Runtime.getRuntime().halt(1)
    }
  }

  private fun peerUser(channel: SocketChannel): String? =
      try {
        channel.getOption(ExtendedSocketOptions.SO_PEERCRED).user().name
      } catch (e: IOException) {
        null
      }

  private class State(var since: Long, starter: Long) {
    var busy = false

    /** A connection is open whose request, and so whose client, is not known yet. */
    var reading = false

    val clients = mutableSetOf(starter)

    fun clientsGone(): Boolean =
        !reading && clients.none { pid -> ProcessHandle.of(pid).map { it.isAlive }.orElse(false) }
  }

  private fun serve(channel: SocketChannel, state: State) {
    val input = DataInputStream(Channels.newInputStream(channel).buffered())
    val out = DataOutputStream(Channels.newOutputStream(channel).buffered())
    val request = CompileProtocol.readRequest(input)
    synchronized(state) {
      state.clients.add(request.clientPid)
      state.reading = false
    }
    val response = run(request)
    try {
      CompileProtocol.writeResponse(out, response)
    } finally {
      if (response.code == CompileProtocol.NOT_RUN && response.log.contains("OutOfMemoryError")) {
        // The compiler's static state is suspect after an OOM: the next request starts a new JVM.
        Runtime.getRuntime().halt(1)
      }
    }
  }

  internal fun run(request: CompileProtocol.Request): CompileProtocol.Response {
    val pid = ProcessHandle.current().pid()
    val bytes = ByteArrayOutputStream()
    return try {
      if (request.tool == "javac") {
        val javac =
            ToolProvider.getSystemJavaCompiler()
                ?: throw IllegalStateException(
                    "no system Java compiler in ${System.getProperty("java.home")}",
                )
        val code = javac.run(null, bytes, bytes, *request.args.toTypedArray())
        return CompileProtocol.Response(code, bytes.toString(StandardCharsets.UTF_8), false, 0, pid)
      }
      val loaded = CompilerLoaders.load(request.compilerClasspath.map { File(it) })
      val code =
          PrintStream(bytes, true, StandardCharsets.UTF_8).use { err ->
            Kotlinc.exec(loaded.loader, err, request.args)
          }
      CompileProtocol.Response(
          code,
          bytes.toString(StandardCharsets.UTF_8),
          loaded.fresh,
          loaded.count,
          pid,
      )
    } catch (t: Throwable) {
      val trace = StringWriter()
      t.printStackTrace(PrintWriter(trace))
      CompileProtocol.Response(CompileProtocol.NOT_RUN, trace.toString(), false, 0, pid)
    }
  }
}

/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

package com.facebook.buck.jvm.cd

import com.facebook.buck.core.build.execution.context.IsolatedExecutionContext
import com.facebook.buck.core.filesystems.AbsPath
import com.facebook.buck.step.StepExecutionResult
import com.facebook.buck.step.StepExecutionResults
import com.facebook.buck.step.isolatedsteps.IsolatedStep
import com.facebook.buck.util.Console
import com.google.common.collect.ImmutableList
import java.io.OutputStream
import java.nio.file.Files
import java.nio.file.Path
import java.util.zip.ZipEntry
import java.util.zip.ZipOutputStream
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNull
import org.junit.Rule
import org.junit.Test
import org.junit.rules.TemporaryFolder

class CompilerDaemonRunnerTest {

  @get:Rule val tempFolder = TemporaryFolder()

  @Test
  fun `one-shot run keeps cached class loaders open for post-run daemon threads`() {
    val jar = Files.createTempFile("compiler-daemon-runner-test", ".jar")
    jar.toFile().deleteOnExit()
    writeJar(jar, "entry.txt")

    var capturedClassLoader: ClassLoader? = null
    val command =
        createCommand(tempFolder.root.toPath()) { context ->
          capturedClassLoader =
              context.classLoaderCache.getClassLoaderForClassPath(
                  null,
                  ImmutableList.of(jar.toUri().toURL()),
              )
        }

    val previousHandler = Thread.getDefaultUncaughtExceptionHandler()
    try {
      CompilerDaemonRunner.run(command)
    } finally {
      Thread.setDefaultUncaughtExceptionHandler(previousHandler)
    }

    assertNotNull(capturedClassLoader)
    assertNotNull(capturedClassLoader!!.getResource("entry.txt"))
  }

  @Test
  fun `close closes cached class loaders for reusable runners`() {
    val jar = tempFolder.newFile("reusable.jar").toPath()
    writeJar(jar, "entry.txt")

    var capturedClassLoader: ClassLoader? = null
    val command =
        createCommand(tempFolder.root.toPath()) { context ->
          capturedClassLoader =
              context.classLoaderCache.getClassLoaderForClassPath(
                  null,
                  ImmutableList.of(jar.toUri().toURL()),
              )
        }

    CompilerDaemonRunner(OutputStream.nullOutputStream(), Console.createNullConsole()).use { runner
      ->
      runner.execute(command)
      assertNotNull(capturedClassLoader!!.getResource("entry.txt"))
    }

    assertNull(capturedClassLoader!!.getResource("entry.txt"))
  }

  private fun createCommand(
      ruleCellRoot: Path,
      action: (IsolatedExecutionContext) -> Unit,
  ): JvmCDCommand {
    val step =
        object : IsolatedStep {
          override fun executeIsolatedStep(context: IsolatedExecutionContext): StepExecutionResult {
            action(context)
            return StepExecutionResults.SUCCESS
          }

          override fun getIsolatedStepDescription(context: IsolatedExecutionContext): String =
              "test-step"

          override fun getShortName(): String = "test-step"
        }
    val stepsBuilder =
        object : BuildCommandStepsBuilder {
          override fun getSteps(): ImmutableList<IsolatedStep> = ImmutableList.of(step)

          override fun getRuleCellRoot(): AbsPath = AbsPath.of(ruleCellRoot)
        }
    return object : JvmCDCommand {
      override fun getBuildCommand(): BuildCommandStepsBuilder = stepsBuilder

      override fun getActionId(): String = "test-action"

      override fun getLoggingLevel(): Int = 0

      override fun postExecute() {}
    }
  }

  private fun writeJar(jar: Path, entryName: String) {
    ZipOutputStream(Files.newOutputStream(jar)).use { zip ->
      zip.putNextEntry(ZipEntry(entryName))
      zip.closeEntry()
    }
  }
}

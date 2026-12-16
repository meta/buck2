/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

package com.facebook.buck.jvm.kotlin.cd.analytics

import java.io.File

/**
 * Where an action ran (`host_kind`) and whether a coding agent started its build (`agent`), read
 * from the environment of the action and of the JVM. A worker gets only the action's own variables
 * with each request; the host and client variables are in the environment buck2 started it with.
 */
data class ActionHost(val hostKind: String, val agent: String?) {

  fun extras(): List<Pair<String, String>> =
      listOfNotNull("host_kind" to hostKind, agent?.let { "agent" to it })

  companion object {
    /**
     * `host_kind`: `re` (Remote Execution), `faas` (a FaaS container, as agents use), `devserver`,
     * `mac`, `windows` or `other`.
     *
     * `agent`: `agentcloud` when an agentcloud (Metamate) session ran the build, `coding_agent` for
     * another coding agent, null otherwise. Remote Execution does not forward the client
     * environment, so `agent` is never set there; join on `build_uuid` instead.
     */
    @JvmStatic
    @JvmOverloads
    fun fromEnv(
        actionEnv: Map<String, String>,
        processEnv: Map<String, String> = System.getenv(),
        osName: String = System.getProperty("os.name", ""),
        hostname: () -> String? = { processEnv["HOSTNAME"] ?: localHostname },
    ): ActionHost {
      val env = processEnv + actionEnv
      val hostKind =
          when {
            env.containsKey("INSIDE_RE_WORKER") -> "re"
            env.containsKey("FAAS_JOB_ID") -> "faas"
            osName.startsWith("Mac") -> "mac"
            osName.startsWith("Windows") -> "windows"
            hostname()?.let { name -> DEVSERVER_PREFIXES.any { name.startsWith(it) } } == true ->
                "devserver"
            else -> "other"
          }
      val agent =
          when {
            hostKind == "re" -> null
            env.containsKey("AGENTCLOUD_SESSION_ID") -> "agentcloud"
            CODING_AGENT_KEYS.any { env.containsKey(it) } -> "coding_agent"
            else -> null
          }
      return ActionHost(hostKind, agent)
    }

    private val DEVSERVER_PREFIXES = listOf("devvm", "devgpu", "devbig")
    private val CODING_AGENT_KEYS =
        listOf("AGENT_SESSION_ID", "CODING_AGENT_METADATA", "META_CLAUDE_CODE_CALLER")

    private val localHostname: String? by lazy {
      try {
        File("/proc/sys/kernel/hostname").takeIf { it.canRead() }?.readText()?.trim()
      } catch (e: Exception) {
        null
      }
    }
  }
}

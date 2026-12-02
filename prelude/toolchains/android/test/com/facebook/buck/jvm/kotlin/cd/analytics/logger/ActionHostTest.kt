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

import org.junit.Assert.assertEquals
import org.junit.Test

internal class ActionHostTest {

  private fun host(
      vararg env: Pair<String, String>,
      osName: String = "Linux",
      hostname: String? = "twshared1.example.com",
  ) = ActionHost.fromEnv(env.toMap(), emptyMap(), osName) { hostname }

  @Test
  fun `remote execution wins and never names an agent`() {
    assertEquals(
        ActionHost("re", null),
        host("INSIDE_RE_WORKER" to "1", "FAAS_JOB_ID" to "j", "AGENTCLOUD_SESSION_ID" to "s"),
    )
  }

  @Test
  fun `a FaaS container run by agentcloud`() {
    assertEquals(
        ActionHost("faas", "agentcloud"),
        host("FAAS_JOB_ID" to "j", "AGENTCLOUD_SESSION_ID" to "s", "AGENT_SESSION_ID" to "a"),
    )
  }

  @Test
  fun `a devserver run by another coding agent`() {
    assertEquals(
        ActionHost("devserver", "coding_agent"),
        host("AGENT_SESSION_ID" to "a", hostname = "devvm1234.abc0.facebook.com"),
    )
  }

  @Test
  fun `laptops and unknown hosts without an agent`() {
    assertEquals(ActionHost("mac", null), host(osName = "Mac OS X"))
    assertEquals(ActionHost("windows", null), host(osName = "Windows 11"))
    assertEquals(ActionHost("other", null), host())
    assertEquals(ActionHost("other", null), host(hostname = null))
  }

  @Test
  fun `a worker reads the host and the client from its own environment`() {
    assertEquals(
        ActionHost("faas", "agentcloud"),
        ActionHost.fromEnv(
            mapOf("BUCK_BUILD_ID" to "b"),
            mapOf("FAAS_JOB_ID" to "j", "AGENTCLOUD_SESSION_ID" to "s"),
            "Linux",
        ) {
          null
        },
    )
  }

  @Test
  fun `extras omit a missing agent`() {
    assertEquals(listOf("host_kind" to "faas"), ActionHost("faas", null).extras())
    assertEquals(
        listOf("host_kind" to "re", "agent" to "x"),
        ActionHost("re", "x").extras(),
    )
  }
}

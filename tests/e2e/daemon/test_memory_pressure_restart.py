# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is dual-licensed under either the MIT license found in the
# LICENSE-MIT file in the root directory of this source tree or the Apache
# License, Version 2.0 found in the LICENSE-APACHE file in the root directory
# of this source tree. You may select, at your option, one of the
# above-listed licenses.

from __future__ import annotations

import asyncio

from buck2.tests.e2e.daemon.test_restart import (
    commands,
    daemon_id,
    gated_command,
    RETRY_NOTICE,
    TIMEOUT,
)
from buck2.tests.e2e_util.api.buck import Buck
from buck2.tests.e2e_util.asserts import expect_failure
from buck2.tests.e2e_util.buck_workspace import buck_test
from later.unittest import TestCase

PRESSURE_REASON = "memory pressure was"

# A restart is never held back for the memory the actions hold. The daemon in these tests
# cannot read that share, which then counts as 100.
ANY_ACTIONS_MEMORY = "[resource_control]\nrestart_max_actions_memory_percent = 101\n"


def configure_memory_pressure_restart(
    buck: Buck, *, min_daemon_age_secs: int = 0, min_command_secs: int = 0
) -> None:
    """Replace the daemon at any memory pressure, for a command that starts once the daemon
    is `min_daemon_age_secs` old, once that command has run for `min_command_secs`."""
    (buck.cwd / ".bucksettings.local.toml").write_text(
        ANY_ACTIONS_MEMORY + "restart_on_memory_pressure = true\n"
        "memory_pressure_restart_percent = 0\n"
        f"memory_pressure_restart_min_daemon_age_secs = {min_daemon_age_secs}\n"
        f"memory_pressure_restart_min_command_secs = {min_command_secs}\n",
        encoding="utf-8",
    )


class MemoryPressureRestartTest(TestCase):
    async def boot(self, buck: Buck) -> str:
        """Starts the daemon, and returns its id."""
        await buck.targets("//:ok")
        return await daemon_id(buck)

    @buck_test(inplace=False, write_invocation_record=True, allow_soft_errors=True)
    async def test_memory_pressure_restarts_the_daemon(self, buck: Buck) -> None:
        min_daemon_age_secs = 5
        configure_memory_pressure_restart(buck, min_daemon_age_secs=min_daemon_age_secs)
        old = await self.boot(buck)
        await asyncio.sleep(min_daemon_age_secs + 1)
        async with commands(buck) as running:
            pending = running.start("restarted")
            # The command is interrupted while its action waits at the gate. Its client runs
            # it again on the replacement, which is too young to be replaced in turn.
            result = await asyncio.wait_for(pending, TIMEOUT)
            self.assertEqual(result.stderr.count(RETRY_NOTICE), 1)
            self.assertIn(PRESSURE_REASON, result.stderr)
            self.assertEqual(result.stdout.count("done:restarted"), 1)
            self.assertIsNotNone(result.invocation_record()["restarted_trace_id"])
            self.assertNotEqual(await daemon_id(buck), old)

    async def assert_not_restarted(self, buck: Buck) -> None:
        old = await self.boot(buck)
        async with commands(buck) as running:
            pending = running.start("kept")
            await running.gate.wait_started("kept")
            # Several times the interval at which the daemon looks at its memory pressure.
            await asyncio.sleep(3)
            running.gate.release()
            result = await asyncio.wait_for(pending, TIMEOUT)
            self.assertNotIn(RETRY_NOTICE, result.stderr)
            self.assertEqual(await daemon_id(buck), old)

    @buck_test(inplace=False, write_invocation_record=True)
    async def test_command_that_starts_on_a_young_daemon_keeps_it(
        self, buck: Buck
    ) -> None:
        configure_memory_pressure_restart(buck, min_daemon_age_secs=3600)
        await self.assert_not_restarted(buck)

    @buck_test(inplace=False, write_invocation_record=True)
    async def test_command_that_has_not_run_long_keeps_the_daemon(
        self, buck: Buck
    ) -> None:
        configure_memory_pressure_restart(buck, min_command_secs=3600)
        await self.assert_not_restarted(buck)

    @buck_test(inplace=False, write_invocation_record=True, allow_soft_errors=True)
    async def test_interrupted_command_reports_its_paging_telemetry(
        self, buck: Buck
    ) -> None:
        # Long enough for the command to write to stdout first. A command that did is not run
        # again, so its record is that of the attempt the restart interrupted.
        configure_memory_pressure_restart(buck, min_command_secs=10)
        await self.boot(buck)
        async with commands(buck) as running:
            request = gated_command(buck, running.gate, "stdout", streaming=True)
            process = await request.start()
            running.raw.append(process)
            assert process.stdout is not None
            prefix = await asyncio.wait_for(process.stdout.readline(), 8)
            self.assertEqual(prefix, b"prefix:stdout\n")
            # start() consumed the creation coroutine; finish the same raw process,
            # retaining the harness's result/exception and invocation-record handling.
            pending = asyncio.ensure_future(
                request._get_result_or_raise_exception(process)
            )
            running.futures.append(pending)
            error = await expect_failure(asyncio.wait_for(pending, TIMEOUT))
            self.assertNotIn(RETRY_NOTICE, error.stderr)
            record = error.invocation_record()
            self.assertIn(PRESSURE_REASON, record.single_error()["message"])
            # The attempt never reached its end on the daemon, which sent the attempt's
            # paging telemetry before it asked for the restart.
            self.assertIsNotNone(record["paging_resident_node_count"])

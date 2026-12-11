# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is dual-licensed under either the MIT license found in the
# LICENSE-MIT file in the root directory of this source tree or the Apache
# License, Version 2.0 found in the LICENSE-APACHE file in the root directory
# of this source tree. You may select, at your option, one of the
# above-listed licenses.

from __future__ import annotations

import asyncio
import json
import tempfile
from pathlib import Path

from buck2.tests.e2e.daemon.test_restart import (
    admin_client,
    commands,
    daemon_id,
    Gate,
    gated_command,
    RETRY_NOTICE,
    TIMEOUT,
)
from buck2.tests.e2e_util.api.buck import Buck
from buck2.tests.e2e_util.asserts import expect_failure
from buck2.tests.e2e_util.buck_workspace import buck_test
from later.unittest import TestCase

PAGE_IN_REASON = "deserializing the values paged in took"
PRESSURE_REASON = "memory pressure was"

# A restart is never held back for the memory the actions hold. The daemon in these tests
# cannot read that share, which then counts as 100.
ANY_ACTIONS_MEMORY = "[resource_control]\nrestart_max_actions_memory_percent = 101\n"


def restarts(enabled: bool) -> str:
    """Whether the daemon may be replaced under memory pressure at all."""
    return f"[daemon]\nrestart_under_memory_pressure = {str(enabled).lower()}\n"


def configure_page_in_restart(
    buck: Buck, *, pressure_percent: int, restart: bool
) -> None:
    """Page out on request, and treat anything paged in as slow. The daemon is replaced
    once the memory pressure of its processes reaches `pressure_percent`, which 0 always
    does and 100 never does here."""
    (buck.cwd / ".bucksettings.local.toml").write_text(
        restarts(True) + "[hydration]\n"
        "enable_paging = true\n"
        # The test pages on whatever volume its temporary directory is on.
        "page_on_remote_volume = true\n"
        "page_out_on_idle = false\n"
        'page_out_policy = "once_per_key"\n'
        'eviction_policy = "on_idle"\n'
        f"restart_on_page_in = {str(restart).lower()}\n"
        "page_in_restart_deser_secs = 0\n"
        "page_in_restart_mb_per_sec = 1000000000\n"
        f"page_in_restart_pressure_percent = {pressure_percent}\n" + ANY_ACTIONS_MEMORY,
        encoding="utf-8",
    )


def configure_memory_pressure_restart(
    buck: Buck,
    *,
    enabled: bool = True,
    min_daemon_age_secs: int = 0,
    min_command_secs: int = 0,
) -> None:
    """Replace the daemon at any memory pressure, for a command that starts once the daemon
    is `min_daemon_age_secs` old, once that command has run for `min_command_secs`. Only
    where `enabled` lets the daemon be replaced under memory pressure at all."""
    (buck.cwd / ".bucksettings.local.toml").write_text(
        restarts(enabled) + "[hydration]\n"
        "restart_on_page_in = false\n"
        + ANY_ACTIONS_MEMORY
        + "restart_on_memory_pressure = true\n"
        "memory_pressure_restart_percent = 0\n"
        f"memory_pressure_restart_min_daemon_age_secs = {min_daemon_age_secs}\n"
        f"memory_pressure_restart_min_command_secs = {min_command_secs}\n",
        encoding="utf-8",
    )


class PageInRestartTest(TestCase):
    async def page_out(self, buck: Buck) -> str:
        """Runs a gated command to its end and pages out what it computed, so that the next
        gated command pages some of it in. Returns the daemon's id."""
        with tempfile.TemporaryDirectory() as directory:
            gate = Gate(Path(directory))
            gate.release()
            await asyncio.wait_for(gated_command(buck, gate, "warm"), TIMEOUT)
        page_out = json.loads(
            (await admin_client(buck).debug("hydration", "page-out")).stdout
        )
        self.assertIsNone(page_out.get("error"))
        self.assertGreater(page_out.get("data_keys_out") or 0, 0, page_out)
        return await daemon_id(buck)

    async def assert_not_restarted(self, buck: Buck) -> None:
        old = await self.page_out(buck)
        async with commands(buck) as running:
            pending = running.start("kept")
            await running.gate.wait_started("kept")
            # Several times the interval at which the daemon looks at what was paged in.
            await asyncio.sleep(3)
            running.gate.release()
            result = await asyncio.wait_for(pending, TIMEOUT)
            self.assertNotIn(RETRY_NOTICE, result.stderr)
            self.assertGreater(
                result.invocation_record().get("page_in_count") or 0,
                0,
                "The command paged values in",
            )
            self.assertEqual(await daemon_id(buck), old)

    # The daemon measures the memory that rebuilt values take up only where it uses jemalloc.
    # Elsewhere that total stays zero, and slow page-in never replaces the daemon.
    @buck_test(
        inplace=False,
        write_invocation_record=True,
        allow_soft_errors=True,
        skip_for_os=["darwin", "windows"],
    )
    async def test_slow_page_in_restarts_the_daemon(self, buck: Buck) -> None:
        configure_page_in_restart(buck, pressure_percent=0, restart=True)
        old = await self.page_out(buck)
        async with commands(buck) as running:
            pending = running.start("restarted")
            # The command is interrupted while its action waits at the gate, and its client
            # runs it again on the replacement, which has nothing paged out.
            result = await asyncio.wait_for(pending, TIMEOUT)
            self.assertEqual(result.stderr.count(RETRY_NOTICE), 1)
            self.assertIn(PAGE_IN_REASON, result.stderr)
            self.assertEqual(result.stdout.count("done:restarted"), 1)
            self.assertIsNotNone(result.invocation_record()["restarted_trace_id"])
            self.assertNotEqual(await daemon_id(buck), old)

    @buck_test(inplace=False, write_invocation_record=True)
    async def test_slow_page_in_below_the_pressure_limit_keeps_the_daemon(
        self, buck: Buck
    ) -> None:
        configure_page_in_restart(buck, pressure_percent=100, restart=True)
        await self.assert_not_restarted(buck)

    @buck_test(inplace=False, write_invocation_record=True)
    async def test_page_in_restart_can_be_turned_off(self, buck: Buck) -> None:
        configure_page_in_restart(buck, pressure_percent=0, restart=False)
        await self.assert_not_restarted(buck)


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
    async def test_daemon_is_kept_where_it_may_not_be_replaced(
        self, buck: Buck
    ) -> None:
        configure_memory_pressure_restart(buck, enabled=False)
        await self.assert_not_restarted(buck)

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

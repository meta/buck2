# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is dual-licensed under either the MIT license found in the
# LICENSE-MIT file in the root directory of this source tree or the Apache
# License, Version 2.0 found in the LICENSE-APACHE file in the root directory
# of this source tree. You may select, at your option, one of the
# above-listed licenses.

"""Run one `buck2 bxl` command in the repository the test runs in.

This is everything `bxl_test` and `check_dependencies_test` need, and nothing
more. Buck2's own e2e harness (`buck_workspace.py` and `api/`) also builds
isolated fixture projects, parametrizes test cases, and wraps every buck2
command in a typed async API, none of which a BXL test uses. Keeping this
separate and standard-library-only means a BXL test anywhere in the repo
depends on no test framework at all.

The environment and cleanup below match what the e2e harness gives an
inplace test, because BXL tests in CI rely on them.
"""

import contextlib
import faulthandler
import hashlib
import os
import platform
import re
import shutil
import signal
import subprocess
import sys
import tempfile
import time
import uuid
from collections.abc import Callable, Iterator
from pathlib import Path

import __manifest__

if sys.platform != "win32":
    import fcntl

# How long a timed-out test's `SIGTERM` handler spends writing what buck2 was
# doing, then killing its daemon. Together well under buck2's test timeout
# grace period, so the test isn't killed before it has stopped its daemon.
_DUMP_SECONDS = 8
_KILL_SECONDS = 3

_Run = Callable[..., subprocess.CompletedProcess[bytes]]


def run_bxl(
    test_id: str,
    *argv: str,
    env: dict[str, str] | None = None,
    expect_failure_msg: str = "",
) -> None:
    """Runs `buck2 bxl <argv>` and fails the test if it doesn't behave.

    `test_id` names the test case (`TestCase.id()`); the isolation directory
    comes from it and from the target, since a template module shared by many
    targets gives every target the same test ids. When `expect_failure_msg`
    is set, the command must fail with stderr matching that regex
    (case-insensitive); otherwise it must succeed.
    """
    executable = os.environ.get("TEST_EXECUTABLE", "buck2")
    isolation = _isolation_dir(test_id)

    def command(*args: str) -> list[str]:
        return [executable, "--isolation-dir", isolation, *args]

    with tempfile.TemporaryDirectory(
        prefix="bxl_test_", ignore_cleanup_errors=True
    ) as base:
        base_env = _command_env(Path(base))
        if sys.platform == "darwin":
            _ensure_fseventsd_running()

        # Only the BXL command gets the caller's environment. Cleanup and the
        # timeout dump shouldn't, for example, upload and await a log because
        # a dependency test asked its query to.
        def run(
            *args: str,
            timeout: float | None = None,
            env: dict[str, str] | None = None,
        ) -> subprocess.CompletedProcess[bytes]:
            return subprocess.run(
                command(*args),
                cwd=Path.cwd(),
                env={**base_env, **(env or {})},
                capture_output=True,
                timeout=timeout,
            )

        try:
            with _dump_on_sigterm(run):
                result = run("bxl", *argv, env=env)
                _check(result, command("bxl", *argv), expect_failure_msg)
        except BaseException:
            with contextlib.suppress(Exception):
                run("kill", timeout=_KILL_SECONDS)
            raise

        # `clean` removes the isolation directory too, so a test that ran a
        # whole-repo query doesn't leave its daemon state behind. A cleanup
        # that fails fails the test, as it did under the e2e harness.
        cleanup = "kill" if os.environ.get("BUCK_E2E_KEEP_TEMP") == "1" else "clean"
        _check(run(cleanup), command(cleanup), "")


def _check(
    result: subprocess.CompletedProcess[bytes],
    cmd: list[str],
    expect_failure_msg: str,
) -> None:
    stdout = result.stdout.decode("utf-8", errors="replace")
    stderr = result.stderr.decode("utf-8", errors="replace")
    if not expect_failure_msg:
        if result.returncode == 0:
            return
        raise AssertionError(
            f"buck2 failed: {' '.join(cmd)}\n{stderr}"
            + (f"\n<stdout>\n{stdout}\n</stdout>" if stdout else "")
        )
    if result.returncode == 0:
        raise AssertionError(
            f"BXL succeeded, but the test expected it to fail with "
            f'"{expect_failure_msg}": {" ".join(cmd)}\n{stdout}{stderr}'
        )
    if not re.search(expect_failure_msg, stderr, re.DOTALL | re.IGNORECASE):
        raise AssertionError(
            f'Did not find pattern: "{expect_failure_msg}" in stderr: "{stderr}"'
        )


def _isolation_dir(test_id: str) -> str:
    # The target tells this test binary apart from the others, or, where the
    # build doesn't record one (the fbsource cell), the path it runs from.
    binary = __manifest__.fbmake["build_rule"] or os.path.realpath(sys.argv[0])
    digest = hashlib.sha256((binary + test_id).encode("utf-8")).hexdigest()[:40]
    # Buck2 on Windows has a problem with relative symlinks
    # over 260 chars, so shorten the hash there.
    return digest[:5] if platform.system() == "Windows" else ".buck_e2e" + digest


def _command_env(base: Path) -> dict[str, str]:
    env = {**os.environ}
    # The buck2 running this test exports its own daemon to the test's
    # environment; the client a test runs isn't run by that daemon's actions
    # and must not be nested in it. `TEST_PILOT` would likewise leak into any
    # Python test the BXL script goes on to run.
    for key in (
        "BUCK2_DAEMON_UUID",
        "BUCK2_DAEMON_USER_VERSION",
        "BUCK2_MAX_BLOCKING_THREADS",
        "BUCK2_TEST_PROXY_BEFORE_EVICT",
        "BUCK2_TEST_PROXY_CLOSE_LIVENESS",
        "BUCK2_TEST_PROXY_HOLD_EXIT",
        "BUCK2_TEST_UNIDAEMON_EVICTION_GATE",
        "TEST_PILOT",
    ):
        env.pop(key, None)

    # The test runner publishes the real per-test budget, which already
    # reflects timeout labels. Honor that budget, minus headroom for the
    # daemon's grace and final cleanup, and never drop below 600s.
    tpx_timeout = os.environ.get("TPX_TIMEOUT_SEC", "")
    self_test_timeout = 600
    if tpx_timeout.isdigit():
        self_test_timeout = max(self_test_timeout, int(tpx_timeout) - 90)

    env.update(
        {
            # Soft errors must not fail a test of somebody else's targets.
            "BUCK2_HARD_ERROR": "false",
            "BUCK2_IGNORE_VERSION_EXTRACTION_FAILURE": "true",
            # Tests run many buck2s and do little else, so keep each daemon
            # small. Windows uses blocking threads for subprocess I/O, which
            # is why only the runtime count is set.
            "BUCK2_RUNTIME_THREADS": "8",
            "BUCK2_SELF_TEST_TIMEOUT_S": str(self_test_timeout),
            "BUCK2_TEST_BLOCK_ON_UPLOAD": "true",
            "BUCK2_TEST_DISABLE_DAEMON_CGROUP": "true",
            "BUCK2_TEST_DISABLE_LOG_UPLOAD": "true",
            "BUCK2_TEST_E2E_DEFAULTS": "true",
            "BUCK2_TEST_EXTRA_EXTERNAL_CONFIG": str(_extra_config(base)),
            "BUCK2_TEST_SKIP_DEFAULT_EXTERNAL_CONFIG": "true",
            "BUCK2_WATCHMAN_TIMEOUT": "30",
            "ENFORCE_DISPATCHER_SET": "true",
            "NO_BUCKD": "0",
            "RUST_BACKTRACE": "1",
            # This has a significant negative impact on Starlark evaluation.
            "RUST_LIB_BACKTRACE": "0",
            "SUPERCONSOLE_TESTING_HEIGHT": "100",
            "SUPERCONSOLE_TESTING_WIDTH": "100",
        }
    )
    if platform.system() == "Windows":
        env["CI"] = "true"
    else:
        env["BUCKD_STARTUP_INIT_TIMEOUT"] = "120"
        env["BUCKD_STARTUP_TIMEOUT"] = "120"
    env.setdefault("BUCK_WRAPPER_UUID", str(uuid.uuid1()))
    return env


def _extra_config(base: Path) -> Path:
    lines = []
    if sys.platform == "linux":
        # In theory this isn't true of all Linux hosts, but our tests rely on
        # it and would break on a host without it.
        lines.append("[host_features]\ngvfs = true\n")
    lines.append("[buildfile]\nextra_for_test = TARGETS.test\n")
    lines.append("[buck2]\nreadonly_outputs = true\n")
    # Each test gets its own daemon, in its own isolation directory.
    lines.append("# daemon routing, appended by the BXL test runner\n")
    lines.append("[buck2]\nshare_daemon = false\n")
    config = base / "extra.bcfg"
    config.write_text("".join(lines))
    return config


@contextlib.contextmanager
def _dump_on_sigterm(run: _Run) -> Iterator[None]:
    """On `SIGTERM`, records what buck2 was doing before killing its daemon.

    A test runner may send `SIGTERM` to a test that timed out before it kills
    it. Without this, a timed-out BXL test in CI leaves nothing to debug.
    """
    if platform.system() == "Windows":
        yield
        return

    def on_sigterm(signum: int, frame: object) -> None:
        try:
            if sys.__stderr__ is not None:
                faulthandler.dump_traceback(file=sys.__stderr__, all_threads=True)
            artifacts = os.environ.get("TEST_RESULT_ARTIFACTS_DIR")
            if artifacts:
                _dump_buck_state(run, Path(artifacts))
                os.write(
                    2,
                    f"Timed out: wrote what buck2 was doing to {artifacts}\n".encode(),
                )
        except Exception:  # noqa: B902
            pass
        finally:
            with contextlib.suppress(Exception):
                run("kill", timeout=_KILL_SECONDS)
            signal.signal(signal.SIGTERM, signal.SIG_DFL)
            os.kill(os.getpid(), signal.SIGTERM)

    try:
        previous = signal.signal(signal.SIGTERM, on_sigterm)
    except ValueError:
        # Not on the main thread, where only signal handlers can be installed.
        yield
        return
    try:
        yield
    finally:
        signal.signal(signal.SIGTERM, previous)
        # The test main prints stacks on `SIGTERM` through `faulthandler`,
        # which `signal` neither sees nor restores.
        if previous in (signal.SIG_DFL, None) and hasattr(faulthandler, "register"):
            with contextlib.suppress(ValueError, OSError, AttributeError):
                faulthandler.register(signal.SIGTERM, all_threads=True, chain=True)


def _dump_buck_state(run: _Run, dest: Path) -> None:
    deadline = time.monotonic() + _DUMP_SECONDS

    def timed(*args: str) -> subprocess.CompletedProcess[bytes]:
        remaining = deadline - time.monotonic()
        if remaining <= 0:
            raise subprocess.TimeoutExpired(list(args), _DUMP_SECONDS)
        return run(*args, timeout=remaining)

    try:
        dest.mkdir(parents=True, exist_ok=True)
        try:
            log = timed("log", "path").stdout.decode().strip()
            if log:
                shutil.copy(Path.cwd() / log, dest)
        except (OSError, subprocess.SubprocessError, UnicodeDecodeError) as e:
            (dest / "buck2_event_log.error.txt").write_text(f"{e}\n")
        for name, args in [
            ("buck2_status", ("status", "--snapshot")),
            ("buck2_what_up", ("log", "what-up")),
        ]:
            try:
                result = timed(*args)
            except (OSError, subprocess.SubprocessError) as e:
                (dest / f"{name}.error.txt").write_text(f"{e}\n")
                continue
            (dest / f"{name}.txt").write_bytes(result.stdout)
            if result.stderr:
                (dest / f"{name}.stderr.txt").write_bytes(result.stderr)
    except Exception:  # noqa: B902
        pass


def _common_dir() -> Path:
    """The directory every test harness on this host locks fseventsd in.

    Another harness restarting watchman at the same time is exactly what the
    lock prevents, so this can't pick a directory of its own.
    """
    if shutil.which("mkscratch") is None:
        return Path(tempfile.gettempdir())
    result = subprocess.run(
        ["mkscratch", "path", "--hash"], capture_output=True, timeout=30
    )
    return Path(result.stdout.decode().strip() or tempfile.gettempdir())


_FSEVENTSD_KICKSTART = "/usr/local/bin/kickstart-fseventsd"
_fseventsd_ready = False


def _ensure_fseventsd_running() -> None:
    """Mac CI VMs boot with fseventsd disabled, so watchman can't watch.

    They ship a sudo-whitelisted script that starts it. A failure here is
    reported and otherwise ignored, since the BXL command may still work.
    """
    global _fseventsd_ready
    if _fseventsd_ready:
        return
    try:
        _start_fseventsd()
    except (OSError, subprocess.SubprocessError) as e:
        print(f"could not start fseventsd: {e}", file=sys.stderr)
        return
    _fseventsd_ready = True


def _start_fseventsd() -> None:
    def run(*args: str, check: bool = False) -> subprocess.CompletedProcess[bytes]:
        return subprocess.run(list(args), timeout=30, check=check)

    def running(process: str) -> bool:
        return run("/usr/bin/pgrep", "-qx", process).returncode == 0

    def wait_until(cond: Callable[[], bool], failure: str) -> None:
        for _ in range(300):
            if cond():
                return
            time.sleep(0.1)
        raise TimeoutError(failure)

    # Test processes run in parallel. The lock serializes the watchman restart
    # below, which is per user like the daemon; the kick itself is idempotent.
    with open(_common_dir() / "fseventsd.lock", "w") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        if running("fseventsd"):
            return
        if not os.access(_FSEVENTSD_KICKSTART, os.X_OK):
            raise FileNotFoundError(
                f"fseventsd is not running and {_FSEVENTSD_KICKSTART} is missing"
            )
        run("/usr/bin/sudo", "-n", _FSEVENTSD_KICKSTART, check=True)
        wait_until(lambda: running("fseventsd"), "fseventsd did not start")
        # A daemon that failed to watch while fseventsd was down may keep
        # failing, and a client that spawns a daemon while the old one is
        # still shutting down times out on its pid lock, so replace it here.
        watchman = shutil.which("watchman") or "/usr/local/bin/watchman"
        if run(watchman, "--no-spawn", "shutdown-server").returncode != 0:
            run("/usr/bin/pkill", "-x", "watchman")
        wait_until(
            lambda: not running("watchman"), "the old watchman daemon did not exit"
        )
        run(watchman, "version", check=True)

# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is dual-licensed under either the MIT license found in the
# LICENSE-MIT file in the root directory of this source tree or the Apache
# License, Version 2.0 found in the LICENSE-APACHE file in the root directory
# of this source tree. You may select, at your option, one of the
# above-listed licenses.

"""Run buck2 with `buck2-bes-forwarder` as its event forwarding helper, against a recording
Build Event Service, and check what the helper received and what reached the server.

    python3 check.py --buck2 <path to buck2> --helper <path to buck2-bes-forwarder>

The Python running this needs `grpcio` and `grpcio-tools`. It writes this project's
`.bucksettings.toml`, which turns event forwarding on for commands whose client sees
`BES_FORWARD` set, links the helper into the project, starts `fake_bes_server.py`, and adds a
`[bes]` section naming that server to this project's `.buckconfig`, which the helper reads.
No `BUCK2_BES_*` setting reaches the helper.

- a build that succeeds, one that fails and a test run each reach the helper with the header,
  the events and the result, and stream a complete invocation to the server;
- a `-c` on the command line reaches the helper's settings, and `-c bes.backend=` turns the
  stream off with one line in the helper's log;
- a command whose client does not set `BES_FORWARD` starts no helper;
- what the helper saved of its input is a log `buck2 log show` reads.
"""

import argparse
import json
import os
import subprocess
import sys
import tempfile
import time
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
from bes_check import Check, generate_stubs, Server  # noqa: E402

SETTINGS = """[client_metadata]
env_vars = ["BES_FORWARD=bes_forward"]

[event_forwarding]
enabled = true
helper = "bes-forwarder"
trigger_client_metadata = ["bes_forward"]
"""


class ForwardedCheck(Check):
    def __init__(self, buck2: str, work: Path, env: dict) -> None:
        super().__init__(buck2, work)
        self.env = env

    def run_with(self, forward: bool, *args: str) -> tuple:
        self.commands += 1
        build_id_file = self.work / f"build-id-{self.commands}"
        env = dict(self.env)
        if forward:
            env["BES_FORWARD"] = "1"
        else:
            env.pop("BES_FORWARD", None)
        start = time.monotonic()
        result = subprocess.run(
            [self.buck2, "--isolation-dir", "besfwd", *args,
             f"--write-build-id={build_id_file}",
             "--client-metadata", "bes_meta_role=forwarder-check"],
            cwd=HERE, capture_output=True, text=True, env=env,
        )
        elapsed = time.monotonic() - start
        build_id = build_id_file.read_text().strip()
        print(f"$ {'BES_FORWARD=1 ' if forward else ''}buck2 {' '.join(args)}: "
              f"exit {result.returncode}, build ID {build_id}, {elapsed:.1f}s")
        return result.returncode, build_id

    def kill(self) -> None:
        subprocess.run([self.buck2, "--isolation-dir", "besfwd", "kill"], cwd=HERE,
                       capture_output=True, env=self.env)


def wait_for(path: Path, seconds: float) -> bool:
    deadline = time.monotonic() + seconds
    while time.monotonic() < deadline:
        if path.exists():
            return True
        time.sleep(0.2)
    return path.exists()


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("--buck2", required=True)
    parser.add_argument("--helper", required=True)
    parser.add_argument("--work")
    args = parser.parse_args()

    work = Path(args.work) if args.work else Path(tempfile.mkdtemp(prefix="buck2-bes-fwd-"))
    (work / "stubs").mkdir(parents=True, exist_ok=True)
    generate_stubs(work / "stubs")
    (HERE / ".bucksettings.toml").write_text(SETTINGS)
    link = HERE / "bes-forwarder"
    if link.is_symlink() or link.exists():
        link.unlink()
    link.symlink_to(os.path.abspath(args.helper))

    server = Server(work, "fwd")
    summaries = work / "summaries"
    tee = work / "tee"
    buckconfig = HERE / ".buckconfig"
    original = buckconfig.read_text()
    buckconfig.write_text(
        original
        + "\n[bes]\n"
        + f"  backend = grpc://127.0.0.1:{server.port}\n"
        + "  event_format = bazel\n"
        + "  results_url = http://from-buckconfig/invocation/\n"
    )
    env = {k: v for k, v in os.environ.items() if not k.startswith("BUCK2_BES_")}
    env["BUCK2_BES_FORWARDER_LOG_DIR"] = str(summaries)
    env["BUCK2_BES_FORWARDER_TEE"] = str(tee)
    check = ForwardedCheck(os.path.abspath(args.buck2), work, env)
    check.kill()
    try:
        rc, build_ok = check.run_with(
            True, "build", "//:ok", "-c", "bes.results_url=http://from-c/invocation/")
        check.expect(rc == 0, "`buck2 build //:ok` succeeds")
        rc, off = check.run_with(True, "build", "//:ok", "-c", "bes.backend=")
        check.expect(rc == 0, "`buck2 build //:ok -c bes.backend=` succeeds")
        rc, build_fail = check.run_with(True, "build", "//:fail")
        check.expect(rc != 0, "`buck2 build //:fail` fails")
        rc, test = check.run_with(True, "test", "//:test_pass", "//:test_fail")
        check.expect(rc != 0, "`buck2 test` fails, as `//:test_fail` does")
        rc, control = check.run_with(False, "build", "//:ok")
        check.expect(rc == 0, "the untriggered `buck2 build //:ok` succeeds")
        for build_id in (build_ok, off, build_fail, test):
            check.expect(wait_for(summaries / f"{build_id}.json", 120),
                         f"the helper for {build_id} wrote its summary")
        time.sleep(2)
    finally:
        check.kill()
        server.stop()
        buckconfig.write_text(original)

    def summary(build_id: str) -> dict:
        path = summaries / f"{build_id}.json"
        return json.loads(path.read_text()) if path.exists() else {}

    for name, build_id, exit_ok, result in (
        ("A build that succeeds", build_ok, True, "build_response errors=0"),
        ("A build that fails", build_fail, False, "build_response errors=1"),
        ("A test run", test, False, "test_response "),
    ):
        print(f"{name}:")
        s = summary(build_id)
        print(f"  helper: {json.dumps({k: s.get(k) for k in ('events', 'events_offered', 'result', 'drain_complete', 'unacked_events', 'elapsed_ms', 'error')})}")
        meta = {m["key"]: m["value"] for m in s.get("client_metadata", [])}
        check.expect(meta.get("bes_forward") == "1",
                     "the header carries the trigger key from `client_metadata.env_vars`")
        check.expect(meta.get("bes_meta_role") == "forwarder-check",
                     "the header carries the `--client-metadata` entry")
        check.expect(bool(s.get("command_line")), "the header carries the command line")
        check.expect(s.get("events", 0) > 0, f"the helper read {s.get('events')} events")
        got = s.get("result") or ""
        check.expect(got.startswith(result), f"the helper read the result ({got})")
        check.expect(s.get("drain_complete") is True, "the server acknowledged every event")
        check.expect(s.get("error") is None, f"the helper reports no error ({s.get('error')})")
        check.expect_complete_stream(server.stream(build_id), exit_ok=exit_ok)
        saved = tee / f"{build_id}.pb.zst"
        shown = subprocess.run([check.buck2, "--isolation-dir", "besfwd", "log", "show", str(saved)],
                               cwd=HERE, capture_output=True, text=True, env=env)
        lines = [line for line in shown.stdout.splitlines() if line.strip()]
        check.expect(shown.returncode == 0 and len(lines) > 1,
                     f"`buck2 log show` reads the saved input ({len(lines)} lines, exit {shown.returncode})")

    stream = server.stream(test)
    statuses = {row["label"]: row["test_status"] for row in stream if row.get("bazel_id") == "test_result"}
    check.expect(statuses.get("//:test_pass") == "PASSED", f"`//:test_pass` is PASSED (results: {statuses})")
    check.expect(statuses.get("//:test_fail") == "FAILED", "`//:test_fail` is FAILED")

    print("The -c on the first build:")
    s = summary(build_ok)
    check.expect("bes.results_url=http://from-c/invocation/" in s.get("config_args", []),
                 f"the helper applied it ({s.get('config_args')})")
    check.expect(s.get("results_url") == f"http://from-c/invocation/{build_ok}",
                 f"it won over the .buckconfig's results_url ({s.get('results_url')})")
    check.expect(s.get("bes") == f"grpc://127.0.0.1:{server.port}",
                 f"the backend came from the .buckconfig ({s.get('bes')})")

    print("A build with -c bes.backend= :")
    s = summary(off)
    check.expect(str(s.get("bes", "")).startswith("BES off:"), f"the helper sent nothing ({s.get('bes')})")
    log_lines = (summaries / f"{off}.log").read_text().splitlines() if (summaries / f"{off}.log").exists() else []
    check.expect(len(log_lines) == 1 and log_lines[0] == s.get("bes"),
                 f"its log holds that one line ({log_lines})")
    check.expect(not server.stream(off), "the server received nothing for it")
    check.expect(s.get("events", 0) > 0 and s.get("result") is not None,
                 "the helper still read the events and the result")

    print("A command whose client does not set BES_FORWARD:")
    check.expect(not (summaries / f"{control}.json").exists(), "no helper ran for it")
    check.expect(not server.stream(control), "the server received nothing for it")

    (HERE / ".bucksettings.toml").unlink()
    link.unlink()
    print(f"recordings: {work}")
    if check.failures:
        print(f"{len(check.failures)} check(s) failed")
        sys.exit(1)
    print("All checks passed.")


if __name__ == "__main__":
    main()

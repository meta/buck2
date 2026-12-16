# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is dual-licensed under either the MIT license found in the
# LICENSE-MIT file in the root directory of this source tree or the Apache
# License, Version 2.0 found in the LICENSE-APACHE file in the root directory
# of this source tree. You may select, at your option, one of the
# above-listed licenses.

script = """
import sys;
if '--list' in sys.argv:
    print('test1\\n')
sys.exit(0)
"""

# Writes into the execution directory the test runner declared as an output of the command,
# next to the infra failure report it asked for, and records which stage wrote it.
script_writing_output = """
import os, sys
report = os.environ["TEST_INFRA_FAILURE_REPORT_PATH"]
with open(os.path.join(os.path.dirname(report), "written_by_test"), "w") as f:
    f.write("list" if "--list" in sys.argv else "run")
if '--list' in sys.argv:
    print('test1\\n')
sys.exit(0)
"""

# Records the `CODING_AGENT_METADATA` the test ran with, next to the infra failure report.
script_recording_coding_agent_metadata = """
import os, sys
if '--list' in sys.argv:
    print('test1\\n')
    sys.exit(0)
report = os.environ["TEST_INFRA_FAILURE_REPORT_PATH"]
with open(os.path.join(os.path.dirname(report), "coding_agent_metadata"), "w") as f:
    f.write(os.environ.get("CODING_AGENT_METADATA", "<unset>"))
sys.exit(0)
"""

# Writes role-distinct output into the declared `OUT_DIR` directory so concurrent test sessions
# produce different content for the same target.
script_concurrent = """
import os, sys
role = os.environ["ROLE"]
target = os.environ["TARGET_NAME"]
with open(os.path.join(os.environ["OUT_DIR"], "marker"), "w") as f:
    f.write(f"{role}:{target}")
sys.exit(0)
"""

# Creates a relative symlink in the declared execution output directory pointing to a build input
# outside that output directory.
script_escaping_symlink = """
import os, sys
if '--list' in sys.argv:
    print('test1\\n')
    sys.exit(0)
out_dir = os.path.dirname(os.environ["TEST_INFRA_FAILURE_REPORT_PATH"])
target = os.path.relpath(os.path.abspath(os.environ["INPUT_FILE"]), os.path.abspath(out_dir))
os.symlink(target, os.path.join(out_dir, "escaping_link"))
sys.exit(0)
"""

# Creates a relative symlink inside the declared execution output directory pointing to a sibling
# file within the same output directory.
script_internal_symlink = """
import os, sys
if '--list' in sys.argv:
    print('test1\\n')
    sys.exit(0)
out_dir = os.path.dirname(os.environ["TEST_INFRA_FAILURE_REPORT_PATH"])
with open(os.path.join(out_dir, "real_file"), "w") as f:
    f.write("ok")
os.symlink("real_file", os.path.join(out_dir, "internal_link"))
sys.exit(0)
"""

def _script(ctx):
    if ctx.attrs.writes_output:
        return script_writing_output
    if ctx.attrs.records_coding_agent_metadata:
        return script_recording_coding_agent_metadata
    if ctx.attrs.concurrent_target_name:
        return script_concurrent
    if ctx.attrs.symlink_output == "escaping":
        return script_escaping_symlink
    if ctx.attrs.symlink_output == "internal":
        return script_internal_symlink
    return script

def _simple_test_impl(ctx):
    out = ctx.actions.declare_output("file", has_content_based_path = False)
    ctx.actions.run(
        ["touch", out.as_output()],
        category = "touch",
    )
    env = {}
    if ctx.attrs.seed:
        env["SEED"] = ctx.attrs.seed
    if ctx.attrs.coding_agent_metadata:
        env["CODING_AGENT_METADATA"] = ctx.attrs.coding_agent_metadata
    if ctx.attrs.concurrent_target_name:
        env["TARGET_NAME"] = ctx.attrs.concurrent_target_name
    if ctx.attrs.symlink_output == "escaping":
        env["INPUT_FILE"] = out
    return [
        DefaultInfo(out),
        ExternalRunnerTestInfo(
            command = ["fbpython", "-c", _script(ctx)],
            use_project_relative_paths = True,
            type = "lionhead",
            supports_test_execution_caching = ctx.attrs.supports_test_execution_caching,
            env = env,
        ),
    ]

simple_test = rule(
    attrs = {
        "coding_agent_metadata": attrs.string(default = ""),
        "concurrent_target_name": attrs.string(default = ""),
        "records_coding_agent_metadata": attrs.bool(default = False),
        "seed": attrs.string(default = ""),
        "supports_test_execution_caching": attrs.bool(default = False),
        "symlink_output": attrs.string(default = ""),
        "writes_output": attrs.bool(default = False),
    },
    impl = _simple_test_impl,
)

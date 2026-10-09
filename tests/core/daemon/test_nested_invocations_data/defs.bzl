# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is dual-licensed under either the MIT license found in the
# LICENSE-MIT file in the root directory of this source tree or the Apache
# License, Version 2.0 found in the LICENSE-APACHE file in the root directory
# of this source tree. You may select, at your option, one of the
# above-listed licenses.

def _normal_impl(ctx):
    out = ctx.actions.declare_output("out.txt", has_content_based_path = False)

    cmd = cmd_args(
        ctx.attrs.buck2_path,
        "build",
        "root//:trivial",
        "-c",
        "nested.buck2_path=" + ctx.attrs.buck2_path,
        "--out",
        out.as_output(),
    )
    ctx.actions.run(
        cmd,
        # Unset the user version. Actions will only sometimes do this, tests always will
        #
        # Unfortunately, no good way to ask for it to be unset, so we do this instead
        env = {"SANDCASTLE_ID": ""},
        local_only = True,
        category = "run",
    )
    return [DefaultInfo(default_output = out)]

def _trace_impl(ctx):
    trace_out = ctx.actions.declare_output("trace_out.txt", has_content_based_path = False)
    nested_out = ctx.actions.declare_output("nested_out.txt", has_content_based_path = False)

    script = ctx.actions.write(
        "script.py",
        """
import subprocess
import sys

buck_path = sys.argv[1]
subprocess.run([buck_path, "debug", "trace-io", "enable"])
    """,
        has_content_based_path = False,
    )
    ctx.actions.run(
        [
            "fbpython",
            script,
            ctx.attrs.buck2_path,
            trace_out.as_output(),
        ],
        local_only = True,
        category = "trace",
    )

    nested_cmd = cmd_args(
        ctx.attrs.buck2_path,
        "build",
        "root//:trivial",
        "-c",
        "nested.buck2_path=" + ctx.attrs.buck2_path,
        "--out",
        nested_out.as_output(),
        hidden = trace_out,
    )
    ctx.actions.run(
        nested_cmd,
        local_only = True,
        category = "run",
    )
    return [DefaultInfo(default_output = nested_out)]

def _daemon_dir_impl(ctx):
    out = ctx.actions.declare_output("daemon_dir.txt", has_content_based_path = False)
    script = ctx.actions.write(
        "daemon_dir.py",
        """
import subprocess
import sys

with open(sys.argv[2], "w") as out:
    subprocess.run([sys.argv[1], "root", "--kind", "daemon"], stdout=out, check=True)
    """,
        has_content_based_path = False,
    )
    ctx.actions.run(
        ["fbpython", script, ctx.attrs.buck2_path, out.as_output()],
        env = {"SANDCASTLE_ID": ""},
        local_only = True,
        category = "daemon_dir",
    )
    return [DefaultInfo(default_output = out)]

def _unreachable_daemon_impl(ctx):
    out = ctx.actions.declare_output("nested.txt", has_content_based_path = False)
    script = ctx.actions.write(
        "nested.py",
        """
import subprocess
import sys

nested = subprocess.run([sys.argv[1], "targets", "root//:trivial"], stderr=subprocess.PIPE, text=True)
with open(sys.argv[2], "w") as out:
    out.write(f"exit code: {nested.returncode}\\n{nested.stderr}")
    """,
        has_content_based_path = False,
    )
    ctx.actions.run(
        ["python3", script, ctx.attrs.buck2_path, out.as_output()],
        local_only = True,
        category = "unreachable_daemon",
    )
    return [DefaultInfo(default_output = out)]

def _nested_build_python():
    return "fbpython" if host_info().os.is_windows else "python3"

def _other_isolation_dir_impl(ctx):
    out = ctx.actions.declare_output("nested.txt", has_content_based_path = False)
    script = ctx.actions.write(
        "nested.py",
        """
import subprocess
import sys

builds = [
    subprocess.Popen(
        [
            sys.argv[1],
            "--isolation-dir",
            "nested",
            "build",
            "root//:slow",
            "-c",
            "nested.buck2_path=" + sys.argv[1],
            "-c",
            "nested.value=" + value,
        ]
    )
    for value in ["a", "b"]
]
exit_codes = [build.wait() for build in builds]
with open(sys.argv[2], "w") as out:
    out.write(f"exit codes: {exit_codes}\\n")
sys.exit(max(exit_codes))
    """,
        has_content_based_path = False,
    )
    ctx.actions.run(
        [_nested_build_python(), script, ctx.attrs.buck2_path, out.as_output()],
        env = {"SANDCASTLE_ID": ""},
        local_only = True,
        category = "other_isolation_dir",
    )
    return [DefaultInfo(default_output = out)]

def _slow_impl(ctx):
    out = ctx.actions.declare_output("slow.txt", has_content_based_path = False)
    ctx.actions.run(
        [_nested_build_python(), "-c", "import sys, time; time.sleep(3); open(sys.argv[1], 'w').close()", out.as_output()],
        local_only = True,
        category = "slow",
    )
    return [DefaultInfo(default_output = out)]

def _platforms_without_network_impl(ctx):
    return [
        DefaultInfo(),
        ExecutionPlatformRegistrationInfo(
            platforms = [
                ExecutionPlatformInfo(
                    label = ctx.label.raw_target(),
                    configuration = ConfigurationInfo(constraints = {}, values = {}),
                    executor_config = CommandExecutorConfig(
                        local_enabled = True,
                        remote_enabled = False,
                        network_access = "none",
                    ),
                ),
            ],
        ),
    ]

# Writes the exit code and stderr of a nested `buck2` to its output.
nested_unreachable_daemon = rule(
    impl = _unreachable_daemon_impl,
    attrs = {
        "buck2_path": attrs.string(),
    },
)

# Actions run in a network namespace of their own, where the daemon's port cannot be reached.
platforms_without_network = rule(
    impl = _platforms_without_network_impl,
    attrs = {},
)

# Runs two builds of `root//:slow` at once in another isolation dir, each with its own config.
nested_other_isolation_dir = rule(
    impl = _other_isolation_dir_impl,
    attrs = {
        "buck2_path": attrs.string(),
    },
)

# Takes long enough to build that two builds of it started together overlap.
slow_build = rule(
    impl = _slow_impl,
    attrs = {},
)

nested_daemon_dir = rule(
    impl = _daemon_dir_impl,
    attrs = {
        "buck2_path": attrs.string(),
    },
)

def _no_buckd_impl(ctx):
    out = ctx.actions.declare_output("out.txt", has_content_based_path = False)

    cmd = cmd_args(
        ctx.attrs.buck2_path,
        ["--isolation-dir", ctx.attrs.isolation_dir] if ctx.attrs.isolation_dir else [],
        "build",
        "--no-buckd",
        "root//:trivial",
        "-c",
        "nested.buck2_path=" + ctx.attrs.buck2_path,
        "--out",
        out.as_output(),
    )
    ctx.actions.run(
        cmd,
        env = {"SANDCASTLE_ID": ""},
        local_only = True,
        category = "run",
    )
    return [DefaultInfo(default_output = out)]

normal_nested_invocation = rule(
    impl = _normal_impl,
    attrs = {
        "buck2_path": attrs.string(),
    },
)

no_buckd_nested_invocation = rule(
    impl = _no_buckd_impl,
    attrs = {
        "buck2_path": attrs.string(),
        # Runs the nested invocation in this isolation dir rather than the outer one.
        "isolation_dir": attrs.string(default = ""),
    },
)

trace_nested_invocation = rule(
    impl = _trace_impl,
    attrs = {
        "buck2_path": attrs.string(),
    },
)

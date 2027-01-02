# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is dual-licensed under either the MIT license found in the
# LICENSE-MIT file in the root directory of this source tree or the Apache
# License, Version 2.0 found in the LICENSE-APACHE file in the root directory
# of this source tree. You may select, at your option, one of the
# above-listed licenses.

"""
Run a crate's Cargo buildscript.
"""

import argparse
import os
import re
import subprocess
import sys
from pathlib import Path
from typing import Any, IO, NamedTuple, Optional


IS_WINDOWS: bool = os.name == "nt"


def normalize_path(path: str) -> str:
    """On Windows, resolve 8.3 short names in an absolute path to long names.

    Any other value is returned as is: `realpath` would resolve a
    `cargo:rustc-env` value such as `x86_64` against the current directory.
    """
    if IS_WINDOWS and os.path.isabs(path):
        return os.path.realpath(path)
    return path


TOOL_CWD: str = normalize_path(os.path.join(os.getcwd(), ""))

# Sentinel used to mark OUT_DIR-relative paths emitted by buildscripts.
# We later replace this sentinel with the actual content-addressed path, once that is known.
OUT_DIR_SENTINEL: str = "${__BUILDSCRIPT_OUT_DIR__}"


def eprint(*args: Any, **kwargs: Any) -> None:
    print(*args, end="\n", file=sys.stderr, flush=True, **kwargs)


def cfg_env(rustc_cfg: Path) -> dict[str, str]:
    """`CARGO_CFG_*` as Cargo sets it: one variable per cfg that `rustc --print cfg` reports,
    including those set by flags such as `--cfg`, with the values of the cfg joined by commas
    and empty for a cfg without a value."""
    values: dict[str, list[str]] = {}
    for line in rustc_cfg.read_text(encoding="utf-8").splitlines():
        name, has_value, value = line.strip().partition("=")
        if not name:
            continue
        cfg_values = values.setdefault(name, [])
        if has_value:
            cfg_values.append(value.strip('"'))

    return {
        "CARGO_CFG_" + name.upper().replace("-", "_"): ",".join(cfg_values)
        for name, cfg_values in values.items()
    }


def create_cwd(path: Path, manifest_dir: Path) -> Path:
    """Create a directory with most of the same contents as manifest_dir, but
    excluding Rustup's rust-toolchain.toml configuration file.

    Keeping rust-toolchain.toml goes wrong in the situation that all of the
    following happen:

      1. toolchains//:rust uses compiler = "rustc", like the
         system_rust_toolchain.

      2. The rustc in $PATH is rustup's rustc shim.

      3. A third-party dependency has both a rust-toolchain.toml and a build.rs
         that runs "rustc" or env::var_os("RUSTC"), such as to inspect `rustc
         --version` or to compile autocfg-style probe code.

    Cargo defines that build scripts run using the package's manifest directory
    as the current directory, so the rustc subprocess spawned from build.rs
    would also run in that manifest directory. But other rustc invocations
    performed by Buck run from the repo root.

    Rustup only looks at one rust-toolchain.toml file, using the nearest one
    present in any parent directory. The file can set `channel` to control which
    installed version of rustc to run.

    It is bad if it's possible for the rustc run by a build script vs rustc run
    by the rest of the build to be different toolchains. In order to configure
    their crate appropriately, build scripts rely on using the same rustc that
    their crate will be later compiled by.

    This problem doesn't happen during Cargo-based builds because rustup
    installs both a cargo shim and a rustc shim. When you run a rustup-managed
    Cargo, one of the first things it does is define a RUSTUP_TOOLCHAIN
    environment variable pointing to the rustup channel id of the currently
    selected cargo. Subsequent invocations of the rustup cargo shim or rustc
    shim with this variable in the environment no longer pay attention to any
    rust-toolchain.toml file.

    We cannot follow the same approach because there is no API in rustup for
    finding out a suitable RUSTUP_TOOLCHAIN value consistent with which
    toolchain "rustc" currently refers to, and even if there were, it isn't
    guaranteed that "rustc" refers to a rustup-managed toolchain in the first
    place.
    """

    path.mkdir(exist_ok=True)

    for dir_entry in manifest_dir.iterdir():
        if dir_entry.name not in ["rust-toolchain", "rust-toolchain.toml"]:
            link = path.joinpath(dir_entry.name)
            link.unlink(missing_ok=True)
            link.symlink_to(
                os.path.relpath(dir_entry, path), target_is_directory=dir_entry.is_dir()
            )

    return path


# In some environments, invoking the rustc binary may actually invoke another
# tool that fetches the binary from a remote location. This fetch may encounter
# network errors. Ideally, build scripts that invoke rustc would reliably fail
# when such a thing happens, but in practice they don't. To mitigate, we
# manually invoke `rustc --version` and make sure that succeeds.
def ensure_rustc_available(
    env: dict[str, str],
    cwd: Path,
    target: str,
) -> None:
    rustc = env.get("RUSTC")
    assert rustc is not None, "RUSTC env is missing"

    # NOTE: `HOST` is optional.
    host = env.get("HOST")

    try:
        # Run through cmd.exe on Windows so if rustc is a batch script
        # (like the command_alias trampoline is), it is found relative to
        # cwd.
        #
        # Executing `os.path.join(cwd, rustc)` would also work, but because
        # of `../` in the path, it's possible to hit path length limits.
        # Resolving it would remove the `..` but then sometimes things
        # fail with exit code `3221225725` ("out of stack memory").
        # I suspect it's some infinite loop brought about by the trampoline
        # and symlinks.
        subprocess.check_output(  # noqa: P204
            [rustc, "--version"],
            cwd=cwd,
            shell=IS_WINDOWS,
        )
        # A multiplexed sysroot may involve another fetch,
        # so pass `--target` to check that too.
        if host != target:
            subprocess.check_output(  # noqa: P204
                [rustc, f"--target={target}", "--version"],
                cwd=cwd,
                shell=IS_WINDOWS,
            )
    except OSError as ex:
        eprint(f"Failed to run {rustc} because {ex}")
        sys.exit(1)
    except subprocess.CalledProcessError as ex:
        eprint(f"Command failed with exit code {ex.returncode}")
        eprint(f"Command: {ex.cmd}")
        if ex.stdout:
            eprint(f"Stdout: {ex.stdout}")
        sys.exit(1)


def run_buildscript(
    buildscript: str,
    env: dict[str, str],
    cwd: Path,
) -> str:
    try:
        # Bytes that are not UTF-8 are kept as surrogates (see `is_utf8`).
        return subprocess.check_output(
            os.path.abspath(buildscript),
            encoding="utf-8",
            errors="surrogateescape",
            env=env,
            cwd=cwd,
        )
    except OSError as ex:
        print(f"Failed to run {buildscript} because {ex}", file=sys.stderr)
        sys.exit(1)
    except subprocess.CalledProcessError as ex:
        # Like Cargo, show what the build script printed before it failed: cc-rs,
        # for one, reports the C compiler's errors on stdout.
        sys.stdout.flush()
        sys.stdout.buffer.write(ex.output.encode("utf-8", errors="surrogateescape"))
        sys.stdout.flush()
        sys.exit(ex.returncode)


def is_utf8(line: str) -> bool:
    try:
        line.encode("utf-8")
        return True
    except UnicodeEncodeError:
        return False


class Args(NamedTuple):
    buildscript: str
    rustc_cfg: Path
    rustc_host_tuple: Optional[Path]
    manifest_dir: Path
    create_cwd: Path
    outfile: IO[str]
    rustc_link_lib: bool
    rustc_link_search: bool


def arg_parse() -> Args:
    parser = argparse.ArgumentParser(description="Run Rust build script")
    parser.add_argument("--buildscript", type=str, required=True)
    parser.add_argument("--rustc-cfg", type=Path, required=True)
    parser.add_argument("--rustc-host-tuple", type=Path)
    parser.add_argument("--manifest-dir", type=Path, required=True)
    parser.add_argument("--create-cwd", type=Path, required=True)
    parser.add_argument("--outfile", type=argparse.FileType("w"), required=True)
    parser.add_argument("--rustc-link-lib", action="store_true")
    parser.add_argument("--rustc-link-search", action="store_true")

    return Args(**vars(parser.parse_args()))


def main() -> None:  # noqa: C901
    args = arg_parse()

    env = cfg_env(args.rustc_cfg)

    out_dir = os.getenv("OUT_DIR")
    assert out_dir is not None, "OUT_DIR env is missing"
    os.makedirs(out_dir, exist_ok=True)
    env["OUT_DIR"] = os.path.abspath(out_dir)

    cwd = create_cwd(args.create_cwd, args.manifest_dir)
    env["CARGO_MANIFEST_DIR"] = os.path.abspath(cwd)

    env = dict(os.environ, **env)

    target = env.get("TARGET")
    if target is None:
        assert args.rustc_host_tuple, "TARGET env is missing"
        with args.rustc_host_tuple.open(encoding="utf-8") as f:
            target = f.read().strip()
            env["TARGET"] = target

    if os.sep in env.get("LD", ""):
        env["LD"] = os.path.abspath(env["LD"])
    if os.sep in env.get("CC", ""):
        env["CC"] = os.path.abspath(env["CC"])
    if os.sep in env.get("CXX", ""):
        env["CXX"] = os.path.abspath(env["CXX"])
    if os.sep in env.get("AR", ""):
        env["AR"] = os.path.abspath(env["AR"])
    if os.sep in env.get("RANLIB", ""):
        env["RANLIB"] = os.path.abspath(env["RANLIB"])
    if os.sep in env.get("TARGET_CC", ""):
        env["TARGET_CC"] = os.path.abspath(env["TARGET_CC"])

    ensure_rustc_available(
        env=env,
        cwd=cwd,
        target=target,
    )

    script_output = run_buildscript(args.buildscript, env=env, cwd=cwd)

    cargo_rustc_cfg_pattern = re.compile("^cargo::?rustc-cfg=(.*)")
    cargo_rustc_env_pattern = re.compile("^cargo::?rustc-env=(.+?)=(.*)")
    cargo_rustc_link_lib_pattern = re.compile("^cargo::?rustc-link-lib=(.*)")
    cargo_rustc_link_search_pattern = re.compile(
        "^cargo::?rustc-link-search=([a-z]+=)?(.+)"
    )
    out_dir_abs = normalize_path(env["OUT_DIR"])

    # Rewrite a path inside OUT_DIR to OUT_DIR_SENTINEL; None if it is elsewhere.
    def reanchor_out_dir(path: str) -> Optional[str]:
        path_norm = normalize_path(path)
        if path_norm == out_dir_abs:
            return OUT_DIR_SENTINEL
        if path_norm.startswith(out_dir_abs + os.sep):
            return OUT_DIR_SENTINEL + path_norm[len(out_dir_abs) :]
        return None

    flags = ""
    for line in script_output.split("\n"):
        if not is_utf8(line):
            # Cargo does not read directives from a line that is not UTF-8.
            print(
                line.encode("utf-8", errors="surrogateescape").decode(
                    "utf-8", errors="replace"
                ),
                end="\n",
            )
            continue
        # Cargo reads each directive from the trimmed line.
        directive = line.strip()
        cargo_rustc_cfg_match = cargo_rustc_cfg_pattern.match(directive)
        if cargo_rustc_cfg_match:
            value = cargo_rustc_cfg_match.group(1)
            flags += f"--cfg={value}\n"
            continue
        cargo_rustc_env_match = cargo_rustc_env_pattern.match(directive)
        if cargo_rustc_env_match:
            key = cargo_rustc_env_match.group(1)
            value = cargo_rustc_env_match.group(2)
            reanchored = reanchor_out_dir(value)
            if reanchored is not None:
                flags += f"--env-set={key}={reanchored}\n"
            else:
                value_norm = normalize_path(value)
                if value_norm.startswith(TOOL_CWD):
                    relative_path = value_norm[len(TOOL_CWD) :]
                    flags += f"--env-set={key}=$(abspath {relative_path})\n"
                else:
                    flags += f"--env-set={key}={value}\n"
            continue
        cargo_rustc_link_lib_match = cargo_rustc_link_lib_pattern.match(directive)
        if args.rustc_link_lib and cargo_rustc_link_lib_match:
            value = cargo_rustc_link_lib_match.group(1)
            flags += f"-l{value}\n"
            continue
        cargo_rustc_link_search_match = cargo_rustc_link_search_pattern.match(directive)
        if args.rustc_link_search and cargo_rustc_link_search_match:
            kind = cargo_rustc_link_search_match.group(1) or ""
            path = cargo_rustc_link_search_match.group(2)
            reanchored = reanchor_out_dir(path)
            if reanchored is not None:
                flags += f"-L{kind}{reanchored}\n"
            else:
                path_norm = normalize_path(path)
                if path_norm.startswith(TOOL_CWD):
                    relative_path = path_norm[len(TOOL_CWD) :]
                    flags += f"-L{kind}$(abspath {relative_path})\n"
                # else: disregard link search not in OUT_DIR or TOOL_CWD
            continue
        print(line, end="\n")
    args.outfile.write(flags)


if __name__ == "__main__":
    main()

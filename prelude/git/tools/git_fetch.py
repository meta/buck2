# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is dual-licensed under either the MIT license found in the
# LICENSE-MIT file in the root directory of this source tree or the Apache
# License, Version 2.0 found in the LICENSE-APACHE file in the root directory
# of this source tree. You may select, at your option, one of the
# above-listed licenses.

import argparse
import os
import shutil
import subprocess
import sys
import time
from enum import Enum
from pathlib import Path
from typing import Dict, List, NamedTuple, Optional


MAX_RETRIES = 5

_FALLBACK_GIT_PATHS = [
    "/usr/bin/git",
    "/usr/local/bin/git",
]

_GIT_ENV = {
    **os.environ,
    # Don't apply the user's git template (init.templateDir). It can install hooks,
    # which would run during the fetch and leave user-specific files in the output.
    "GIT_TEMPLATE_DIR": "",
    # Always store refs as files: reftable gives its files random names.
    "GIT_DEFAULT_REF_FORMAT": "files",
}

# Fetching needs the user's config, for example for credentials. Rewriting the
# result doesn't, and settings like pack.compression would change the output.
_GIT_ENV_NO_USER_CONFIG = {
    **_GIT_ENV,
    "GIT_CONFIG_GLOBAL": "/dev/null",
    "GIT_CONFIG_NOSYSTEM": "1",
}


def _find_git(explicit: Optional[str] = None) -> str:
    if explicit:
        return explicit
    found = shutil.which("git")
    if found:
        return found
    for path in _FALLBACK_GIT_PATHS:
        if Path(path).is_file():
            return path
    return "git"


def run(
    cmd: List[str],
    check: bool,
    retries: int = MAX_RETRIES,
    env: Dict[str, str] = _GIT_ENV,
) -> str:
    print(f"Running {cmd}", file=sys.stderr)
    try:
        proc = subprocess.run(
            cmd,
            env=env,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            encoding="utf-8",
            check=check,
        )
    except OSError as ex:
        print(ex, file=sys.stderr)
        sys.exit(1)
    except subprocess.CalledProcessError as ex:
        print(ex.stderr, file=sys.stderr)
        if "The requested URL returned error: 429" in ex.stderr and retries > 0:
            time.sleep(2 ** (MAX_RETRIES - retries))
            return run(cmd, check, retries - 1, env)
        sys.exit(ex.returncode)
    return proc.stdout


class ObjectFormat(str, Enum):
    Sha1 = "sha1"
    Sha256 = "sha256"


class Args(NamedTuple):
    git: Optional[str]
    git_dir: Path
    work_tree: Path
    object_format: ObjectFormat
    repo: str
    rev: str
    update_submodules: bool


def arg_parse() -> Args:
    parser = argparse.ArgumentParser()
    parser.add_argument("--git", type=str, required=False, default=None)
    parser.add_argument("--git-dir", type=Path, required=True)
    parser.add_argument("--work-tree", type=Path, required=True)
    parser.add_argument("--object-format", type=ObjectFormat, required=False)
    parser.add_argument("--update-submodules", action="store_true", required=False)
    parser.add_argument("--repo", type=str, required=True)
    parser.add_argument("--rev", type=str, required=True)
    return Args(**vars(parser.parse_args()))


def git_configure(git: List[str]):
    # Override if someone has `[core] autocrlf = true` in their global gitconfig
    # on a Windows machine. That causes LF to be converted into CRLF when
    # checking out text files, which is not desired here. Unix and Windows
    # should produce identical directory as output.
    run([*git, "config", "core.autocrlf", "false"], check=False)


def git_normalize(git: List[str], git_dir: Path) -> None:
    """Make the repository depend only on the fetched commit.

    Otherwise each fetch of the same commit gives a different output.
    """

    def run_local(*args: str) -> None:
        run([*git, *args], check=True, env=_GIT_ENV_NO_USER_CONFIG)

    # Contains the URL after applying the user's url.<base>.insteadOf. A submodule
    # only has it if the commit is not the tip of the remote's default branch.
    (git_dir / "FETCH_HEAD").unlink(missing_ok=True)
    # The index records times and inodes of the work tree. This writes one without.
    run_local("read-tree", "HEAD")
    # Servers may pack the same objects differently each time. -F compresses them
    # again instead of copying the server's data. Threads make the result vary, and
    # searching for deltas takes longer than it is worth for a single commit.
    run_local("-c", "pack.threads=1", "repack", "-q", "-a", "-d", "-F", "--window=0")


def git_normalize_submodule(git_bin: List[str], git_dir: Path) -> None:
    # Cloning a submodule also fetches the remote's default branch, which moves.
    # HEAD is detached, so nothing needs the refs, and without them the repack
    # drops the objects of that branch.
    (git_dir / "packed-refs").unlink(missing_ok=True)
    shutil.rmtree(git_dir / "refs")
    (git_dir / "refs").mkdir()
    git_normalize([*git_bin, f"--git-dir={git_dir}"], git_dir)


def main() -> None:
    args = arg_parse()

    args.work_tree.mkdir(exist_ok=True)

    # Don't run the hooks of the user's core.hooksPath either. Set on the command
    # line rather than in the repository's config, so that it also covers the
    # init and submodule clones. The other settings keep files out of the
    # repository that differ between fetches: reflogs, the socket of the file
    # system monitor, and the shared part of a split index.
    git_bin = [
        _find_git(args.git),
        "-c",
        "core.hooksPath=/dev/null",
        "-c",
        "core.logAllRefUpdates=false",
        "-c",
        "core.fsmonitor=false",
        "-c",
        "core.splitIndex=false",
    ]
    git = [*git_bin, f"--git-dir={args.git_dir}", f"--work-tree={args.work_tree}"]
    if args.object_format is None:
        object_format_args = []
    else:
        object_format_args = ["--object-format", args.object_format]

    run([*git, "init"] + object_format_args, check=True)
    git_configure(git)
    run([*git, "remote", "remove", "origin"], check=False)
    run([*git, "remote", "add", "origin", args.repo], check=True)
    run([*git, "fetch", "--depth=1", "origin", args.rev], check=True)

    fetch_head = run([*git, "rev-parse", "FETCH_HEAD"], check=True)
    fetch_head = fetch_head.strip()
    if fetch_head != args.rev:
        raise RuntimeError(
            f"fetched the wrong commit: expected {args.rev}, fetched {fetch_head}"
        )

    run([*git, "checkout", "FETCH_HEAD"], check=True)

    if args.update_submodules:
        git_in_worktree = [
            *git_bin,
            f"--git-dir={os.path.abspath(args.git_dir)}",
            # `git submodule` does not accept `--work-tree`, so run it from the worktree.
            "-C",
            str(args.work_tree),
        ]
        run(
            [
                *git_in_worktree,
                "submodule",
                "update",
                "--init",
                "--recursive",
                "--depth=1",
            ],
            check=True,
        )
        submodule_git_dirs = run(
            [
                *git_in_worktree,
                "submodule",
                "foreach",
                "--quiet",
                "--recursive",
                "git rev-parse --absolute-git-dir",
            ],
            check=True,
        )
        for submodule_git_dir in submodule_git_dirs.splitlines():
            git_normalize_submodule(git_bin, Path(submodule_git_dir))

    # `git init` records the absolute path of the work tree. Submodules have a
    # relative path, which they need.
    run([*git, "config", "--unset", "core.worktree"], check=True)
    git_normalize(git, args.git_dir)


if __name__ == "__main__":
    main()

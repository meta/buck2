# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is dual-licensed under either the MIT license found in the
# LICENSE-MIT file in the root directory of this source tree or the Apache
# License, Version 2.0 found in the LICENSE-APACHE file in the root directory
# of this source tree. You may select, at your option, one of the
# above-listed licenses.

"""Single-action launcher for native Kosabi source-only ABI generation.

Supports:
- Tier 1 (`native` / `fallback`): runs the native `rokoko-kosabi` binary
  directly, converts its class-usage report into Buck2's `dep-file.txt`, and
  optionally falls back to a secondary command (e.g. `kotlincd`) on refusal
  exit codes (default: exit code 3).
- Tier 2 (`ksp2_native`): orchestrates `rokoko-stubgen -> Ksp2Runner ->
  rokoko-kosabi` inside one Remote Execution action, merging KSP-generated
  sources and resources deterministically without `kotlinc`, `javac`, or
  `JarDirectoryStep`.
"""

import argparse
import json
import os
import pathlib
import shutil
import subprocess
import sys
import tempfile
import urllib.parse
import zipfile
from typing import Dict, List, Optional, Sequence, Set, Tuple

ZIP_FIXED_TIME: Tuple[int, int, int, int, int, int] = (1985, 2, 1, 0, 0, 0)


def _read_lines(path: pathlib.Path) -> List[str]:
    if not path.is_file():
        return []
    return [
        line.rstrip("\r\n")
        for line in path.read_text(encoding="utf-8").splitlines()
        if line.strip()
    ]


def _read_json_list(path: pathlib.Path) -> List[str]:
    data = json.loads(path.read_text(encoding="utf-8"))
    if not isinstance(data, list) or not all(isinstance(x, str) for x in data):
        raise ValueError(f"Expected JSON list of strings in {path}")
    return data


def _read_json_dict(path: pathlib.Path) -> Dict[str, str]:
    data = json.loads(path.read_text(encoding="utf-8"))
    if not isinstance(data, dict) or not all(
        isinstance(k, str) and isinstance(v, str) for k, v in data.items()
    ):
        raise ValueError(f"Expected JSON object of strings in {path}")
    return data


def _read_jar_to_jar_dir_map(path: Optional[pathlib.Path]) -> Dict[str, str]:
    """Reads jar->dir mappings from JSON `[jar, dir_or_empty, ...]` or `<jar> <dir>` lines."""
    mapping: Dict[str, str] = {}
    if path is None or not path.is_file():
        return mapping
    text = path.read_text(encoding="utf-8")
    stripped = text.lstrip()
    if stripped.startswith("["):
        items = json.loads(text)
        if not isinstance(items, list) or len(items) % 2 != 0:
            raise ValueError(f"Expected even-length JSON list in {path}")
        for idx in range(0, len(items), 2):
            jar_raw, dir_raw = items[idx], items[idx + 1]
            if jar_raw and dir_raw:
                jar_path = os.path.normpath(str(jar_raw)).replace("\\", "/")
                dir_path = os.path.normpath(str(dir_raw)).replace("\\", "/")
                mapping[jar_path] = dir_path
        return mapping
    for line in text.splitlines():
        line = line.strip()
        if not line:
            continue
        parts = line.split(" ", 1)
        if len(parts) == 2 and parts[1].strip():
            jar_path = os.path.normpath(parts[0]).replace("\\", "/")
            dir_path = os.path.normpath(parts[1]).replace("\\", "/")
            mapping[jar_path] = dir_path
    return mapping


def _relativize_to_root(raw_path: str, project_root: pathlib.Path) -> Optional[str]:
    """Relativizes a path inside `project_root`; returns None for external paths (e.g. JDK)."""
    candidate = pathlib.Path(raw_path)
    if candidate.is_absolute():
        resolved_root = project_root.resolve()
        try:
            rel = candidate.resolve(strict=False).relative_to(resolved_root)
        except ValueError:
            try:
                rel = candidate.relative_to(project_root)
            except ValueError:
                return None
        return rel.as_posix()
    normalized = os.path.normpath(raw_path).replace("\\", "/")
    if normalized.startswith("../") or normalized == "..":
        return None
    return normalized


def parse_usage_report(
    report_paths: Sequence[pathlib.Path],
    project_root: pathlib.Path,
) -> Dict[str, Set[str]]:
    """Parses `jar:file://<jar>!/<class>` reports into `{rel_jar: {class_path, ...}}`."""
    used: Dict[str, Set[str]] = {}
    for report_path in report_paths:
        if not report_path.is_file():
            continue
        for raw_line in report_path.read_text(encoding="utf-8").splitlines():
            line = raw_line.strip()
            if not line:
                continue
            if line.startswith("jar:file://") and "!/" in line:
                jar_part, class_part = line[len("jar:file://") :].split("!/", 1)
                jar_path = urllib.parse.unquote(jar_part)
                class_path = urllib.parse.unquote(class_part).lstrip("/")
                rel_jar = _relativize_to_root(jar_path, project_root)
                if rel_jar is not None and class_path:
                    used.setdefault(rel_jar, set()).add(class_path)
            elif line.startswith("file://"):
                file_path = urllib.parse.unquote(line[len("file://") :])
                rel_path = _relativize_to_root(file_path, project_root)
                if rel_path is not None:
                    used.setdefault(rel_path, set())
    return used


def write_dep_file(
    report_paths: Sequence[pathlib.Path],
    jar_to_jar_dir_map_path: Optional[pathlib.Path],
    dep_file_output: Optional[pathlib.Path],
    used_classes_json_output: Optional[pathlib.Path],
    project_root: pathlib.Path,
) -> None:
    """Writes Buck2 `dep-file.txt` (matching `DepFileUtils.usedClassesToDepFile`) and optional JSON."""
    used_classes = parse_usage_report(report_paths, project_root)

    if used_classes_json_output is not None:
        used_classes_json_output.parent.mkdir(parents=True, exist_ok=True)
        serializable = {
            jar: sorted(classes) for jar, classes in sorted(used_classes.items())
        }
        used_classes_json_output.write_text(json.dumps(serializable), encoding="utf-8")

    if dep_file_output is None:
        return

    jar_to_jar_dir = _read_jar_to_jar_dir_map(jar_to_jar_dir_map_path)
    all_used_paths: Set[str] = set()
    for rel_jar, classes in used_classes.items():
        jar_dir = jar_to_jar_dir.get(rel_jar)
        if jar_dir is None or not classes:
            all_used_paths.add(rel_jar)
        else:
            for used_class in classes:
                all_used_paths.add(
                    os.path.normpath(f"{jar_dir}/{used_class}").replace("\\", "/")
                )

    dep_file_output.parent.mkdir(parents=True, exist_ok=True)
    lines = sorted(all_used_paths)
    content = ("\n".join(lines) + "\n") if lines else ""
    dep_file_output.write_text(content, encoding="utf-8")


def _is_ignored_kosabi_stub(entry_name: str) -> bool:
    name = entry_name.replace("\\", "/").rsplit("/", 1)[-1]
    return name.startswith("kosabi_stub.android.") and name.endswith(".kt")


def _extract_generated_sources(
    src_zip: pathlib.Path, dest_dir: pathlib.Path
) -> List[str]:
    """Extracts generated `.kt`/`.java` files from `Ksp2Runner`'s `.src.zip` in sorted order."""
    extracted: List[str] = []
    if not src_zip.is_file():
        return extracted
    with zipfile.ZipFile(src_zip, "r") as zf:
        for info in sorted(zf.infolist(), key=lambda i: i.filename):
            if info.is_dir():
                continue
            name = info.filename
            if not (name.endswith(".kt") or name.endswith(".java")):
                continue
            if _is_ignored_kosabi_stub(name):
                continue
            target = dest_dir / name
            target.parent.mkdir(parents=True, exist_ok=True)
            target.write_bytes(zf.read(info))
            extracted.append(str(target))
    return extracted


def _merge_resources_into_jar(
    jar_path: pathlib.Path, resources_dir: pathlib.Path
) -> None:
    """Deterministically merges KSP-generated classes/resources into `jar_path`."""
    extra_files: List[Tuple[str, pathlib.Path]] = []
    if resources_dir.is_dir():
        for root, _, files in os.walk(resources_dir):
            for fname in files:
                full = pathlib.Path(root) / fname
                rel = full.relative_to(resources_dir).as_posix()
                extra_files.append((rel, full))
    if not extra_files:
        return

    entries: Dict[str, bytes] = {}
    if jar_path.is_file():
        with zipfile.ZipFile(jar_path, "r") as zf:
            for info in zf.infolist():
                if not info.is_dir():
                    entries[info.filename] = zf.read(info)
    for rel, full in sorted(extra_files, key=lambda pair: pair[0]):
        entries[rel] = full.read_bytes()

    tmp_jar = jar_path.with_suffix(".jar.tmp")
    with zipfile.ZipFile(tmp_jar, "w", compression=zipfile.ZIP_DEFLATED) as zf:
        for name in sorted(entries.keys()):
            info = zipfile.ZipInfo(filename=name, date_time=ZIP_FIXED_TIME)
            info.compress_type = zipfile.ZIP_DEFLATED
            zf.writestr(info, entries[name])
    os.replace(tmp_jar, jar_path)


def _explode_jar_to_dir(jar_path: pathlib.Path, output_dir: pathlib.Path) -> None:
    """Explodes `jar_path` into `output_dir` for downstream `per_class` dep-files."""
    if output_dir.exists():
        shutil.rmtree(output_dir)
    output_dir.mkdir(parents=True, exist_ok=True)
    if not jar_path.is_file():
        return
    with zipfile.ZipFile(jar_path, "r") as zf:
        for info in zf.infolist():
            if info.is_dir():
                continue
            target = output_dir / info.filename
            target.parent.mkdir(parents=True, exist_ok=True)
            target.write_bytes(zf.read(info))


def _cleanup_partial_outputs(paths: Sequence[Optional[pathlib.Path]]) -> None:
    for path in paths:
        if path is None or not path.exists():
            continue
        if path.is_dir():
            shutil.rmtree(path, ignore_errors=True)
        else:
            path.unlink(missing_ok=True)


def _parse_exit_codes(raw: str) -> Set[int]:
    codes: Set[int] = set()
    for part in raw.split(","):
        part = part.strip()
        if part:
            codes.add(int(part))
    return codes


def _build_kosabi_argfile(
    base_argfile: pathlib.Path,
    dest_argfile: pathlib.Path,
    usage_report_path: Optional[pathlib.Path],
    extra_sources: Sequence[str],
) -> None:
    lines = [line for line in _read_lines(base_argfile) if line != "-classpath="]
    if usage_report_path is not None:
        lines.extend(["-P", f"plugin:buck_deps_tracker:out={usage_report_path}"])
    lines.extend(extra_sources)
    dest_argfile.write_text("\n".join(lines) + "\n", encoding="utf-8")


def _run_stubgen_stage(
    stubgen_cmd_file: pathlib.Path,
    stubs_dir: pathlib.Path,
) -> int:
    stubs_dir.mkdir(parents=True, exist_ok=True)
    stubgen_cmd = [
        token.replace("__KOSABI_STUBS_DIR__", str(stubs_dir))
        for token in _read_json_list(stubgen_cmd_file)
    ]
    return subprocess.run(stubgen_cmd, check=False).returncode


def _run_ksp2_stage(
    ksp2_cmd_file: pathlib.Path,
    ksp2_env_file: Optional[pathlib.Path],
    ksp2_classpath_file: Optional[pathlib.Path],
    stubs_dir: Optional[pathlib.Path],
    work_dir: pathlib.Path,
    ksp_classes_res_dir: pathlib.Path,
) -> Tuple[int, Optional[pathlib.Path], List[str]]:
    ksp_gen_zip = work_dir / "ksp_generated.src.zip"
    ksp_usage = work_dir / "ksp_usage.txt"
    ksp_classes_res_dir.mkdir(parents=True, exist_ok=True)

    replacements = {
        "__KSP2_GENERATED_ZIP__": str(ksp_gen_zip),
        "__KSP2_CLASSES_OUT__": str(ksp_classes_res_dir),
        "__KSP2_DEP_FILE__": str(ksp_usage),
    }
    if ksp2_classpath_file is not None:
        cp_lines = _read_lines(ksp2_classpath_file)
        if stubs_dir is not None:
            cp_lines.append(str(stubs_dir))
        cp_override = work_dir / "ksp2_classpath.txt"
        cp_override.write_text(
            "\n".join(cp_lines) + ("\n" if cp_lines else ""), encoding="utf-8"
        )
        replacements["__KSP2_CLASSPATH_FILE__"] = str(cp_override)

    ksp2_cmd = _read_json_list(ksp2_cmd_file)
    for placeholder, value in replacements.items():
        ksp2_cmd = [token.replace(placeholder, value) for token in ksp2_cmd]

    ksp2_env = os.environ.copy()
    if ksp2_env_file is not None:
        ksp2_env.update(_read_json_dict(ksp2_env_file))

    rc = subprocess.run(ksp2_cmd, env=ksp2_env, check=False).returncode
    if rc != 0:
        return rc, None, []
    usage_out = ksp_usage if ksp_usage.is_file() else None
    extra_sources = _extract_generated_sources(
        ksp_gen_zip, work_dir / "ksp_extracted_srcs"
    )
    return 0, usage_out, extra_sources


def _parse_args(argv: Sequence[str]) -> argparse.Namespace:
    parser = argparse.ArgumentParser(
        description="Native Kosabi single-action Buck2 runner"
    )
    parser.add_argument("--kosabi-cmd-file", required=True)
    parser.add_argument("--kosabi-argfile", required=True)
    parser.add_argument("--output-jar", required=True)
    parser.add_argument("--output-dir", default=None)
    parser.add_argument("--dep-file", default=None)
    parser.add_argument("--used-classes-json", default=None)
    parser.add_argument("--jar-to-jar-dir-map", default=None)
    parser.add_argument("--fallback-cmd-file", default=None)
    parser.add_argument("--fallback-env-file", default=None)
    parser.add_argument("--fallback-exit-codes", default="3")
    parser.add_argument("--stubgen-cmd-file", default=None)
    parser.add_argument("--ksp2-cmd-file", default=None)
    parser.add_argument("--ksp2-env-file", default=None)
    parser.add_argument("--ksp2-classpath-file", default=None)
    return parser.parse_args(argv)


def _maybe_fallback(
    rc: int,
    fallback_cmd_file: Optional[pathlib.Path],
    fallback_env_file: Optional[pathlib.Path],
    fallback_codes: Set[int],
    output_jar: pathlib.Path,
    output_dir: Optional[pathlib.Path],
    dep_file: Optional[pathlib.Path],
    used_classes_json: Optional[pathlib.Path],
) -> int:
    if fallback_cmd_file is not None and rc in fallback_codes:
        return _run_fallback(
            fallback_cmd_file=fallback_cmd_file,
            fallback_env_file=fallback_env_file,
            output_jar=output_jar,
            output_dir=output_dir,
            dep_file=dep_file,
            used_classes_json=used_classes_json,
        )
    return rc


def run(argv: Sequence[str]) -> int:
    args = _parse_args(argv)
    project_root = pathlib.Path.cwd()
    output_jar = pathlib.Path(args.output_jar)
    output_dir = pathlib.Path(args.output_dir) if args.output_dir else None
    dep_file = pathlib.Path(args.dep_file) if args.dep_file else None
    used_classes_json = (
        pathlib.Path(args.used_classes_json) if args.used_classes_json else None
    )
    jar_to_jar_dir_map = (
        pathlib.Path(args.jar_to_jar_dir_map) if args.jar_to_jar_dir_map else None
    )
    fallback_cmd = (
        pathlib.Path(args.fallback_cmd_file) if args.fallback_cmd_file else None
    )
    fallback_env = (
        pathlib.Path(args.fallback_env_file) if args.fallback_env_file else None
    )
    fallback_codes = _parse_exit_codes(args.fallback_exit_codes)

    with tempfile.TemporaryDirectory(prefix="kosabi_runner_") as tmp_str:
        work_dir = pathlib.Path(tmp_str)
        report_paths: List[pathlib.Path] = []
        extra_sources: List[str] = []
        ksp_classes_res_dir = work_dir / "ksp_classes_and_resources"
        stubs_dir: Optional[pathlib.Path] = None

        if args.stubgen_cmd_file:
            stubs_dir = work_dir / "stubs"
            rc = _run_stubgen_stage(pathlib.Path(args.stubgen_cmd_file), stubs_dir)
            if rc != 0:
                return _maybe_fallback(
                    rc,
                    fallback_cmd,
                    fallback_env,
                    fallback_codes,
                    output_jar,
                    output_dir,
                    dep_file,
                    used_classes_json,
                )

        if args.ksp2_cmd_file:
            rc, ksp_usage, extra_sources = _run_ksp2_stage(
                ksp2_cmd_file=pathlib.Path(args.ksp2_cmd_file),
                ksp2_env_file=(
                    pathlib.Path(args.ksp2_env_file) if args.ksp2_env_file else None
                ),
                ksp2_classpath_file=(
                    pathlib.Path(args.ksp2_classpath_file)
                    if args.ksp2_classpath_file
                    else None
                ),
                stubs_dir=stubs_dir,
                work_dir=work_dir,
                ksp_classes_res_dir=ksp_classes_res_dir,
            )
            if rc != 0:
                return _maybe_fallback(
                    rc,
                    fallback_cmd,
                    fallback_env,
                    fallback_codes,
                    output_jar,
                    output_dir,
                    dep_file,
                    used_classes_json,
                )
            if ksp_usage is not None:
                report_paths.append(ksp_usage)

        want_usage = dep_file is not None or used_classes_json is not None
        kosabi_usage = (work_dir / "kosabi_usage.txt") if want_usage else None
        effective_argfile = work_dir / "kosabi.argfile"
        _build_kosabi_argfile(
            pathlib.Path(args.kosabi_argfile),
            effective_argfile,
            kosabi_usage,
            extra_sources,
        )

        output_jar.parent.mkdir(parents=True, exist_ok=True)
        kosabi_cmd = _read_json_list(pathlib.Path(args.kosabi_cmd_file)) + [
            f"@{effective_argfile}"
        ]
        rc = subprocess.run(kosabi_cmd, check=False).returncode
        if rc != 0:
            return _maybe_fallback(
                rc,
                fallback_cmd,
                fallback_env,
                fallback_codes,
                output_jar,
                output_dir,
                dep_file,
                used_classes_json,
            )

        if kosabi_usage is not None:
            if not kosabi_usage.is_file():
                print(
                    f"kosabi_runner: expected class-usage report at {kosabi_usage} "
                    "when dep-file or used-classes-json is requested",
                    file=sys.stderr,
                )
                return 2
            report_paths.append(kosabi_usage)
        if ksp_classes_res_dir.is_dir():
            _merge_resources_into_jar(output_jar, ksp_classes_res_dir)
        if output_dir is not None:
            _explode_jar_to_dir(output_jar, output_dir)

        write_dep_file(
            report_paths=report_paths,
            jar_to_jar_dir_map_path=jar_to_jar_dir_map,
            dep_file_output=dep_file,
            used_classes_json_output=used_classes_json,
            project_root=project_root,
        )
        return 0


def _run_fallback(
    fallback_cmd_file: pathlib.Path,
    fallback_env_file: Optional[pathlib.Path],
    output_jar: pathlib.Path,
    output_dir: Optional[pathlib.Path],
    dep_file: Optional[pathlib.Path],
    used_classes_json: Optional[pathlib.Path],
) -> int:
    _cleanup_partial_outputs([output_jar, output_dir, dep_file, used_classes_json])
    replacements = {
        "__KOSABI_OUTPUT_JAR__": str(output_jar),
        "__KOSABI_OUTPUT_DIR__": str(output_dir) if output_dir is not None else "",
        "__KOSABI_DEP_FILE__": str(dep_file) if dep_file is not None else "",
    }
    cmd = _read_json_list(fallback_cmd_file)
    for placeholder, value in replacements.items():
        cmd = [token.replace(placeholder, value) for token in cmd]
    env = os.environ.copy()
    if fallback_env_file is not None:
        env.update(_read_json_dict(fallback_env_file))
    rc = subprocess.run(cmd, env=env, check=False).returncode
    if (
        rc == 0
        and output_dir is not None
        and not output_dir.exists()
        and output_jar.is_file()
    ):
        _explode_jar_to_dir(output_jar, output_dir)
    return rc


if __name__ == "__main__":
    sys.exit(run(sys.argv[1:]))

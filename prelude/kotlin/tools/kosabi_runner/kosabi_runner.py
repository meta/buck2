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
  against a same-filesystem staging directory, validates ZIP CRCs, path
  confinement, usage reports, and ABI directories before publishing via
  `os.replace` with rollback on failure, and optionally falls back to a
  secondary command (e.g. `kotlincd`, staged on the same filesystem and
  published through the same helper) on deterministic typed refusal exit codes
  (default: exit code 3) or recoverable `KosabiError` compile diagnostics when
  `--fallback-on-frontend-error` is enabled.
- Tier 2 (`ksp2_native` / `ksp2_fallback`): orchestrates `rokoko-stubgen ->
  Ksp2Runner -> rokoko-kosabi` inside one Remote Execution action, prepending
  KSP-generated classes/resources onto `rokoko-kosabi`'s classpath (`-classpath`
  and `-cp`) and passing `--extra-output-dir` so `rokoko-kosabi` packages all
  entries deterministically with `remove_classes`, manifest, and service
  merging.
"""

import argparse
import json
import os
import pathlib
import shutil
import stat
import subprocess
import sys
import tempfile
import urllib.parse
import zipfile
from typing import Any, Dict, List, Optional, Sequence, Set, Tuple

ZIP_FIXED_TIME: Tuple[int, int, int, int, int, int] = (1985, 2, 1, 0, 0, 0)
TIMEOUT_EXIT_CODE: int = 124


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


def _validate_safe_rel_path(entry_name: str, context: str) -> str:
    """Validates a relative archive or dep-file path against traversal and control chars."""
    if not entry_name or "\\" in entry_name:
        raise ValueError(f"unsafe path in {context}: {entry_name!r}")
    if any(ord(ch) < 0x20 or ord(ch) == 0x7F for ch in entry_name):
        raise ValueError(f"control character in {context}: {entry_name!r}")
    if entry_name.startswith("/"):
        raise ValueError(f"absolute path in {context}: {entry_name!r}")
    parts = entry_name.split("/")
    if any(part in ("", ".", "..") for part in parts):
        raise ValueError(f"invalid path segment in {context}: {entry_name!r}")
    return entry_name


def _read_jar_to_jar_dir_map(
    path: Optional[pathlib.Path],
) -> Tuple[Dict[str, str], Optional[Set[str]]]:
    """Reads jar->dir mappings and optional declared-jar set from JSON or `<jar> <dir>` lines."""
    mapping: Dict[str, str] = {}
    if path is None or not path.is_file():
        return mapping, None
    text = path.read_text(encoding="utf-8")
    stripped = text.lstrip()
    if stripped.startswith("["):
        items = json.loads(text)
        if not isinstance(items, list) or len(items) % 2 != 0:
            raise ValueError(f"Expected even-length JSON list in {path}")
        declared: Set[str] = set()
        for idx in range(0, len(items), 2):
            jar_raw, dir_raw = items[idx], items[idx + 1]
            if jar_raw:
                jar_path = os.path.normpath(str(jar_raw)).replace("\\", "/")
                declared.add(jar_path)
                if dir_raw:
                    dir_path = os.path.normpath(str(dir_raw)).replace("\\", "/")
                    mapping[jar_path] = dir_path
        return mapping, declared
    for line in text.splitlines():
        line = line.strip()
        if not line:
            continue
        parts = line.split(" ", 1)
        if len(parts) == 2 and parts[1].strip():
            jar_path = os.path.normpath(parts[0]).replace("\\", "/")
            dir_path = os.path.normpath(parts[1]).replace("\\", "/")
            mapping[jar_path] = dir_path
    return mapping, set(mapping.keys()) if mapping else None


def _relativize_to_root(raw_path: str, project_root: pathlib.Path) -> Optional[str]:
    """Relativizes a path inside `project_root`; returns None for external paths (e.g. JDK)."""
    candidate = pathlib.Path(raw_path)
    if candidate.is_absolute():
        try:
            rel = candidate.relative_to(project_root)
        except ValueError:
            resolved_root = project_root.resolve()
            try:
                rel = candidate.resolve(strict=False).relative_to(resolved_root)
            except ValueError:
                return None
        return os.path.normpath(rel.as_posix()).replace("\\", "/")
    normalized = os.path.normpath(raw_path).replace("\\", "/")
    if normalized.startswith("../") or normalized == "..":
        return None
    return normalized


def _expand_with_resolved_aliases(
    rel_paths: Set[str], project_root: pathlib.Path
) -> Set[str]:
    """Adds canonicalized in-repo symlink targets for declared inputs (e.g. Buck symlinked jars)."""
    expanded = set(rel_paths)
    resolved_root = project_root.resolve()
    for rel in rel_paths:
        full = project_root / rel
        if full.is_symlink():
            try:
                target_rel = full.resolve(strict=False).relative_to(resolved_root)
                expanded.add(os.path.normpath(target_rel.as_posix()).replace("\\", "/"))
            except ValueError:
                pass
    return expanded


def _parse_usage_line(
    line: str,
    report_path: pathlib.Path,
    project_root: pathlib.Path,
    used: Dict[str, Set[str]],
) -> None:
    if line.startswith("jar:file://"):
        if "!/" not in line:
            raise ValueError(
                f"malformed jar URI in usage report {report_path}: {line!r}"
            )
        jar_part, class_part = line[len("jar:file://") :].split("!/", 1)
        jar_path = urllib.parse.unquote(jar_part)
        class_path = urllib.parse.unquote(class_part).lstrip("/")
        if not jar_path or not class_path:
            raise ValueError(
                f"empty jar or class in usage report {report_path}: {line!r}"
            )
        if any(ord(ch) < 0x20 or ord(ch) == 0x7F for ch in jar_path):
            raise ValueError(
                f"control character in jar path in {report_path}: {jar_path!r}"
            )
        safe_class = _validate_safe_rel_path(class_path, str(report_path))
        rel_jar = _relativize_to_root(jar_path, project_root)
        if rel_jar is not None:
            safe_jar = _validate_safe_rel_path(rel_jar, str(report_path))
            used.setdefault(safe_jar, set()).add(safe_class)
        return
    if line.startswith("file://"):
        file_path = urllib.parse.unquote(line[len("file://") :])
        if not file_path:
            raise ValueError(f"empty file URI in usage report {report_path}: {line!r}")
        if any(ord(ch) < 0x20 or ord(ch) == 0x7F for ch in file_path):
            raise ValueError(
                f"control character in file path in {report_path}: {file_path!r}"
            )
        rel_path = _relativize_to_root(file_path, project_root)
        if rel_path is not None:
            safe_path = _validate_safe_rel_path(rel_path, str(report_path))
            used.setdefault(safe_path, set())
        return
    raise ValueError(f"unrecognized line in usage report {report_path}: {line!r}")


def parse_usage_report(
    report_paths: Sequence[pathlib.Path],
    project_root: pathlib.Path,
) -> Dict[str, Set[str]]:
    """Parses `jar:file://<jar>!/<class>` reports into `{rel_jar: {class_path, ...}}`.

    Fails closed on any missing report file, control character, or unrecognized line.
    """
    used: Dict[str, Set[str]] = {}
    for report_path in report_paths:
        if not report_path.is_file():
            raise ValueError(f"missing class-usage report: {report_path}")
        for raw_line in report_path.read_text(encoding="utf-8").splitlines():
            line = raw_line.strip()
            if not line:
                continue
            _parse_usage_line(line, report_path, project_root, used)
    return used


def _collect_argfile_classpath(
    argfile: pathlib.Path, project_root: pathlib.Path
) -> Set[str]:
    """Collects normalized relative classpath and friend jar paths from a kosabi argfile."""
    declared: Set[str] = set()
    raw_lines = _read_lines(argfile)
    idx = 0
    while idx < len(raw_lines):
        tok = raw_lines[idx]
        cp_val: Optional[str] = None
        for prefix in ("-classpath=", "-cp=", "-Xfriend-paths="):
            if tok.startswith(prefix):
                cp_val = tok[len(prefix) :]
                break
        if cp_val is not None:
            sep = "," if tok.startswith("-Xfriend-paths=") else ":"
            for item in cp_val.split(sep):
                item = item.strip()
                if item:
                    rel = _relativize_to_root(item, project_root)
                    if rel is not None:
                        declared.add(rel)
            idx += 1
        elif tok in ("-classpath", "-cp") and idx + 1 < len(raw_lines):
            for item in raw_lines[idx + 1].split(":"):
                item = item.strip()
                if item:
                    rel = _relativize_to_root(item, project_root)
                    if rel is not None:
                        declared.add(rel)
            idx += 2
        else:
            idx += 1
    return declared


def write_dep_file(
    report_paths: Sequence[pathlib.Path],
    jar_to_jar_dir_map_path: Optional[pathlib.Path],
    dep_file_output: Optional[pathlib.Path],
    used_classes_json_output: Optional[pathlib.Path],
    project_root: pathlib.Path,
    declared_classpath: Optional[Set[str]] = None,
    *,
    native_absence_guards: bool = False,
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

    jar_to_jar_dir, declared_jars = _read_jar_to_jar_dir_map(jar_to_jar_dir_map_path)
    allowed_inputs: Optional[Set[str]] = None
    if declared_jars is not None or declared_classpath is not None:
        raw_allowed: Set[str] = set()
        if declared_jars is not None:
            raw_allowed.update(declared_jars)
        if declared_classpath is not None:
            raw_allowed.update(declared_classpath)
        allowed_inputs = _expand_with_resolved_aliases(raw_allowed, project_root)

    all_used_paths: Set[str] = set()
    for rel_jar, classes in used_classes.items():
        if allowed_inputs is not None and rel_jar not in allowed_inputs:
            raise ValueError(f"usage report references undeclared input: {rel_jar!r}")
        jar_dir = jar_to_jar_dir.get(rel_jar)
        if jar_dir is None or not classes:
            all_used_paths.add(rel_jar)
        else:
            all_used_paths.update(
                _mapped_usage_selectors(
                    project_root, rel_jar, jar_dir, classes, native_absence_guards
                )
            )

    dep_file_output.parent.mkdir(parents=True, exist_ok=True)
    lines = sorted(all_used_paths)
    content = ("\n".join(lines) + "\n") if lines else ""
    dep_file_output.write_text(content, encoding="utf-8")


def _mapped_usage_selectors(
    project_root: pathlib.Path,
    rel_jar: str,
    jar_dir: str,
    classes: set[str],
    native_absence_guards: bool,
) -> set[str]:
    jar_path = project_root / rel_jar
    jar_dir_path = project_root / jar_dir
    if native_absence_guards and not jar_path.is_file():
        raise ValueError(f"usage report mapped ABI JAR does not exist: {rel_jar!r}")
    verify_entries = jar_dir_path.exists() or jar_path.exists()
    if verify_entries and not jar_dir_path.is_dir():
        raise ValueError(f"usage report mapped abi_dir does not exist: {jar_dir!r}")
    selectors = set()
    missing = {}
    for used_class in classes:
        selector = _validate_safe_rel_path(
            os.path.normpath(f"{jar_dir}/{used_class}").replace("\\", "/"), "dep-file"
        )
        if verify_entries and not (project_root / selector).is_file():
            missing[used_class] = selector
        else:
            selectors.add(selector)
    if not missing:
        return selectors
    if not native_absence_guards or not jar_path.is_file():
        raise ValueError(
            f"usage report references missing abi_dir entry: {min(missing.values())!r}"
        )
    # Native usage also records negative reads (including earlier classpath roots).
    # Keep the whole JAR digest for those roots so adding a class invalidates the cache.
    # Never hide an inconsistent exploded ABI when the class actually exists in its JAR.
    try:
        with zipfile.ZipFile(jar_path) as jar:
            for entry, selector in sorted(missing.items()):
                if entry in jar.NameToInfo:
                    raise ValueError(
                        f"usage report references missing abi_dir entry: {selector!r}"
                    )
    except zipfile.BadZipFile as exc:
        raise ValueError(f"invalid mapped ABI JAR: {rel_jar!r}") from exc
    return selectors | {rel_jar}


def _is_ignored_kosabi_stub(entry_name: str) -> bool:
    name = entry_name.replace("\\", "/").rsplit("/", 1)[-1]
    return name.startswith("kosabi_stub.android.") and name.endswith(".kt")


def _validate_jar(jar_path: pathlib.Path) -> Set[str]:
    """Validates ZIP integrity (CRC-32), entry path confinement, and duplicate names."""
    if not jar_path.is_file() or jar_path.is_symlink():
        raise ValueError(f"jar does not exist as a regular file: {jar_path}")
    entries: Set[str] = set()
    try:
        with zipfile.ZipFile(jar_path, "r") as zf:
            bad_member = zf.testzip()
            if bad_member is not None:
                raise ValueError(f"corrupt zip entry {bad_member!r} in {jar_path}")
            for info in zf.infolist():
                if info.is_dir():
                    continue
                mode = info.external_attr >> 16
                if stat.S_ISLNK(mode):
                    raise ValueError(
                        f"symlink entry not allowed in {jar_path}: {info.filename!r}"
                    )
                safe_name = _validate_safe_rel_path(info.filename, str(jar_path))
                if safe_name in entries:
                    raise ValueError(f"duplicate entry in {jar_path}: {safe_name!r}")
                entries.add(safe_name)
    except zipfile.BadZipFile as exc:
        raise ValueError(f"invalid zip archive {jar_path}: {exc}") from exc
    return entries


def _extract_generated_sources(
    src_zip: pathlib.Path, dest_dir: pathlib.Path
) -> List[str]:
    """Extracts generated `.kt`/`.java` files from `Ksp2Runner`'s `.src.zip` safely."""
    extracted: List[str] = []
    if not src_zip.is_file():
        return extracted
    _validate_jar(src_zip)
    dest_dir.mkdir(parents=True, exist_ok=True)
    dest_resolved = dest_dir.resolve()
    with zipfile.ZipFile(src_zip, "r") as zf:
        for info in sorted(zf.infolist(), key=lambda i: i.filename):
            if info.is_dir():
                continue
            safe_name = _validate_safe_rel_path(info.filename, str(src_zip))
            if not (safe_name.endswith(".kt") or safe_name.endswith(".java")):
                continue
            if _is_ignored_kosabi_stub(safe_name):
                continue
            target = (dest_dir / safe_name).resolve()
            if not target.is_relative_to(dest_resolved):
                raise ValueError(f"zip entry escapes destination dir: {safe_name!r}")
            target.parent.mkdir(parents=True, exist_ok=True)
            target.write_bytes(zf.read(info))
            extracted.append(str(target))
    return extracted


def _dir_has_files(path: pathlib.Path) -> bool:
    if not path.is_dir():
        return False
    for _, _, files in os.walk(path):
        if files:
            return True
    return False


def _verify_dir_matches_jar(root_dir: pathlib.Path, jar_path: pathlib.Path) -> None:
    """Verifies `root_dir` has no symlinks and matches `AbiDirWriter.writeAbiOutputDir` CRC files."""
    if root_dir.is_symlink() or not root_dir.is_dir():
        raise ValueError(f"abi output dir is not a real directory: {root_dir}")
    dir_entries: Dict[str, pathlib.Path] = {}
    for walk_root, dirnames, filenames in os.walk(root_dir, followlinks=False):
        walk_path = pathlib.Path(walk_root)
        for dname in dirnames:
            dpath = walk_path / dname
            if dpath.is_symlink():
                raise ValueError(f"symlink directory not allowed in abi dir: {dpath}")
        for fname in filenames:
            fpath = walk_path / fname
            if fpath.is_symlink() or not fpath.is_file():
                raise ValueError(f"non-regular file not allowed in abi dir: {fpath}")
            rel = fpath.relative_to(root_dir).as_posix()
            dir_entries[rel] = fpath

    with zipfile.ZipFile(jar_path, "r") as zf:
        jar_entries = {
            info.filename: info for info in zf.infolist() if not info.is_dir()
        }
        if set(dir_entries.keys()) != set(jar_entries.keys()):
            raise ValueError(
                f"fallback output_dir entries mismatch jar {jar_path}: "
                f"missing={sorted(set(jar_entries) - set(dir_entries))}, "
                f"extra={sorted(set(dir_entries) - set(jar_entries))}"
            )
        for name, fpath in dir_entries.items():
            expected_crc = f"{jar_entries[name].CRC:x}".encode("ascii")
            actual = fpath.read_bytes()
            if actual != expected_crc:
                raise ValueError(
                    f"fallback output_dir CRC mismatch for {name!r} against {jar_path}: "
                    f"expected {expected_crc!r}, got {actual!r}"
                )


def _normalize_exit_code(rc: int) -> int:
    if rc < 0:
        return 128 + (-rc)
    return rc


def _is_recoverable_compile_error(
    stderr_text: str,
    known_sources: Optional[Set[str]] = None,
    known_source_archives: Optional[Set[str]] = None,
) -> bool:
    """Matches exact `KosabiError::{Frontend,Lowering,Parse}` terminal driver lines.

    Checks only the terminal `error:` driver line; for parse errors, requires the
    reported source path to match either a loose `.kt`/`.kts` input or a Kotlin
    member (`<archive>!/<entry.kt|kts>`) of a declared source archive passed to
    `rokoko-kosabi` (preventing false positives from I/O diagnostics).
    """
    error_lines = [
        line.strip()
        for line in stderr_text.splitlines()
        if line.strip().startswith("error:")
    ]
    if not error_lines:
        return False
    terminal = error_lines[-1]
    if terminal in ("error: frontend errors:", "error: lowering errors:"):
        return True
    if terminal.startswith("error: ") and ": parse error: " in terminal:
        src_part = terminal[len("error: ") :].split(": parse error: ", 1)[0]
        if "!/" in src_part:
            archive_part, member_part = src_part.split("!/", 1)
            if not (member_part.endswith(".kt") or member_part.endswith(".kts")):
                return False
            try:
                _validate_safe_rel_path(member_part, "parse error archive member")
            except ValueError:
                return False
            if known_source_archives is not None:
                return archive_part in known_source_archives
            return (
                archive_part.endswith(".zip") or archive_part.endswith(".jar")
            ) and (" " not in archive_part)
        if known_sources is not None:
            return src_part in known_sources
        return (src_part.endswith(".kt") or src_part.endswith(".kts")) and (
            " " not in src_part
        )
    return False


def _explode_jar_to_dir(
    jar_path: pathlib.Path, output_dir: pathlib.Path, validated: bool = False
) -> None:
    """Writes per-entry hex CRC-32 files matching `AbiDirWriter.writeAbiOutputDir`."""
    if not validated:
        _validate_jar(jar_path)
    if output_dir.exists():
        shutil.rmtree(output_dir)
    output_dir.mkdir(parents=True, exist_ok=True)
    root_resolved = output_dir.resolve()
    with zipfile.ZipFile(jar_path, "r") as zf:
        for info in zf.infolist():
            if info.is_dir():
                continue
            safe_name = _validate_safe_rel_path(info.filename, str(jar_path))
            target = (output_dir / safe_name).resolve()
            if not target.is_relative_to(root_resolved):
                raise ValueError(f"zip entry escapes output dir: {safe_name!r}")
            target.parent.mkdir(parents=True, exist_ok=True)
            target.write_bytes(f"{info.CRC:x}".encode("ascii"))


def _cleanup_partial_outputs(paths: Sequence[Optional[pathlib.Path]]) -> None:
    for path in paths:
        if path is None or not path.exists():
            continue
        if path.is_dir() and not path.is_symlink():
            shutil.rmtree(path)
        else:
            path.unlink()


def _replace_file_same_fs(src: pathlib.Path, dst: pathlib.Path) -> None:
    dst.parent.mkdir(parents=True, exist_ok=True)
    try:
        os.replace(src, dst)
    except OSError:
        fd, tmp_name = tempfile.mkstemp(prefix=".kosabi_pub_", dir=dst.parent)
        os.close(fd)
        tmp_path = pathlib.Path(tmp_name)
        try:
            shutil.copyfile(src, tmp_path)
            os.replace(tmp_path, dst)
        except Exception:
            if tmp_path.exists():
                tmp_path.unlink()
            raise


def _replace_dir_same_fs(src: pathlib.Path, dst: pathlib.Path) -> None:
    dst.parent.mkdir(parents=True, exist_ok=True)
    if dst.exists():
        shutil.rmtree(dst)
    try:
        os.replace(src, dst)
    except OSError:
        staged_parent = pathlib.Path(
            tempfile.mkdtemp(prefix=".kosabi_dir_pub_", dir=dst.parent)
        )
        staged_dir = staged_parent / "dir"
        try:
            shutil.copytree(src, staged_dir)
            os.replace(staged_dir, dst)
        finally:
            if staged_parent.exists():
                shutil.rmtree(staged_parent)


def _publish_staged_outputs(
    file_pairs: Sequence[Tuple[pathlib.Path, pathlib.Path]],
    dir_pair: Optional[Tuple[pathlib.Path, pathlib.Path]],
) -> None:
    """Publishes staged files/dir via same-filesystem `os.replace`, rolling back on failure."""
    published: List[pathlib.Path] = []
    try:
        for src, dst in file_pairs:
            _replace_file_same_fs(src, dst)
            published.append(dst)
        if dir_pair is not None:
            src_dir, dst_dir = dir_pair
            _replace_dir_same_fs(src_dir, dst_dir)
            published.append(dst_dir)
    except Exception:
        _cleanup_partial_outputs(published)
        raise


def _parse_exit_codes(raw: str) -> Set[int]:
    codes: Set[int] = set()
    for part in raw.split(","):
        part = part.strip()
        if part:
            codes.add(int(part))
    return codes


def _prepend_cp(cp_val: str, prepend_str: Optional[str]) -> str:
    if prepend_str is None:
        return cp_val
    return f"{prepend_str}:{cp_val}" if cp_val else prepend_str


def _rewrite_classpath_token(
    raw_lines: Sequence[str],
    idx: int,
    prepend_str: Optional[str],
    lines: List[str],
) -> Optional[int]:
    tok = raw_lines[idx]
    for prefix in ("-classpath=", "-cp="):
        if tok.startswith(prefix):
            cp_val = _prepend_cp(tok[len(prefix) :], prepend_str)
            if cp_val:
                lines.append(f"{prefix}{cp_val}")
            return idx + 1
    if tok in ("-classpath", "-cp") and idx + 1 < len(raw_lines):
        lines.extend([tok, _prepend_cp(raw_lines[idx + 1], prepend_str)])
        return idx + 2
    return None


_ARGFILE_VALUE_FLAGS: Set[str] = {
    "-P",
    "-module-name",
    "-jvm-target",
    "-language-version",
    "-api-version",
    "-jdk-home",
    "--extra-output-dir",
    "--refusal-json",
}


def _record_source_token(
    tok: str, known_sources: Set[str], known_source_archives: Set[str]
) -> None:
    if tok.startswith("-"):
        return
    if tok.endswith(".kt") or tok.endswith(".kts"):
        known_sources.add(tok)
    elif tok.endswith(".zip") or tok.endswith(".jar"):
        known_source_archives.add(tok)


def _build_kosabi_argfile(
    base_argfile: pathlib.Path,
    dest_argfile: pathlib.Path,
    scratch_output_jar: pathlib.Path,
    refusal_json_path: Optional[pathlib.Path],
    usage_report_path: Optional[pathlib.Path],
    extra_sources: Sequence[str],
    prepend_classpath_dir: Optional[pathlib.Path] = None,
    extra_output_dir: Optional[pathlib.Path] = None,
) -> Tuple[Set[str], Set[str]]:
    """Rewrites `base_argfile` into `dest_argfile`, returning `(known_sources, known_source_archives)`."""
    raw_lines = _read_lines(base_argfile)
    lines: List[str] = []
    known_sources: Set[str] = set()
    known_source_archives: Set[str] = set()
    saw_classpath = False
    prepend_str = (
        str(prepend_classpath_dir) if prepend_classpath_dir is not None else None
    )
    idx = 0
    while idx < len(raw_lines):
        tok = raw_lines[idx]
        if tok == "-d" and idx + 1 < len(raw_lines):
            lines.extend(["-d", str(scratch_output_jar)])
            idx += 2
        elif tok.startswith("-d="):
            lines.append(f"-d={scratch_output_jar}")
            idx += 1
        elif tok in _ARGFILE_VALUE_FLAGS and idx + 1 < len(raw_lines):
            lines.extend([tok, raw_lines[idx + 1]])
            idx += 2
        else:
            next_idx = _rewrite_classpath_token(raw_lines, idx, prepend_str, lines)
            if next_idx is not None:
                saw_classpath = True
                idx = next_idx
            else:
                _record_source_token(tok, known_sources, known_source_archives)
                lines.append(tok)
                idx += 1

    if prepend_str is not None and not saw_classpath:
        lines.append(f"-classpath={prepend_str}")
    if refusal_json_path is not None:
        lines.append(f"--refusal-json={refusal_json_path}")
    if extra_output_dir is not None:
        lines.append(f"--extra-output-dir={extra_output_dir}")
    if usage_report_path is not None:
        lines.extend(["-P", f"plugin:buck_deps_tracker:out={usage_report_path}"])
    for src in extra_sources:
        _record_source_token(src, known_sources, known_source_archives)
    lines.extend(extra_sources)
    dest_argfile.write_text("\n".join(lines) + "\n", encoding="utf-8")
    return known_sources, known_source_archives


def _read_refusal_summary(refusal_json: pathlib.Path) -> Optional[str]:
    if not refusal_json.is_file():
        return None
    try:
        text = refusal_json.read_text(encoding="utf-8").strip()
    except OSError:
        return None
    return text or None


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
    parser.add_argument(
        "--fallback-on-frontend-error", action="store_true", default=False
    )
    parser.add_argument("--fallback-on-timeout", action="store_true", default=False)
    parser.add_argument("--kosabi-timeout-ms", type=int, default=0)
    parser.add_argument("--stubgen-cmd-file", default=None)
    parser.add_argument("--stubgen-fallback-exit-codes", default="")
    parser.add_argument("--ksp2-cmd-file", default=None)
    parser.add_argument("--ksp2-env-file", default=None)
    parser.add_argument("--ksp2-classpath-file", default=None)
    parser.add_argument("--ksp2-fallback-exit-codes", default="")
    parser.add_argument("--prepared-ksp2-sources")
    parser.add_argument("--prepared-ksp2-classes")
    parser.add_argument("--prepared-ksp2-usage")
    args = parser.parse_args(argv)
    handoff = (
        args.prepared_ksp2_sources,
        args.prepared_ksp2_classes,
        args.prepared_ksp2_usage,
    )
    if any(handoff) and (
        not all(handoff)
        or args.stubgen_cmd_file
        or args.ksp2_cmd_file
        or args.fallback_cmd_file
    ):
        parser.error(
            "prepared KSP2 requires sources, classes and usage, without embedded stages or fallback"
        )
    return args


def _maybe_fallback(
    rc: int,
    fallback_cmd_file: Optional[pathlib.Path],
    fallback_env_file: Optional[pathlib.Path],
    fallback_codes: Set[int],
    work_dir: pathlib.Path,
    project_root: pathlib.Path,
    output_jar: pathlib.Path,
    output_dir: Optional[pathlib.Path],
    dep_file: Optional[pathlib.Path],
    used_classes_json: Optional[pathlib.Path],
    jar_to_jar_dir_map: Optional[pathlib.Path],
    reason: str,
) -> int:
    if fallback_cmd_file is not None and rc in fallback_codes:
        return _run_fallback(
            fallback_cmd_file=fallback_cmd_file,
            fallback_env_file=fallback_env_file,
            work_dir=work_dir,
            project_root=project_root,
            output_jar=output_jar,
            output_dir=output_dir,
            dep_file=dep_file,
            used_classes_json=used_classes_json,
            jar_to_jar_dir_map=jar_to_jar_dir_map,
            fallback_reason=reason,
        )
    return _normalize_exit_code(rc)


def _run_kosabi_and_promote(
    args: argparse.Namespace,
    work_dir: pathlib.Path,
    project_root: pathlib.Path,
    output_jar: pathlib.Path,
    output_dir: Optional[pathlib.Path],
    dep_file: Optional[pathlib.Path],
    used_classes_json: Optional[pathlib.Path],
    jar_to_jar_dir_map: Optional[pathlib.Path],
    fallback_cmd: Optional[pathlib.Path],
    fallback_env: Optional[pathlib.Path],
    fallback_codes: Set[int],
    report_paths: List[pathlib.Path],
    extra_sources: Sequence[str],
    ksp_classes_res_dir: pathlib.Path,
) -> int:
    nk_out_dir = work_dir / "nk_out"
    nk_out_dir.mkdir(parents=True, exist_ok=True)
    scratch_jar = nk_out_dir / output_jar.name
    refusal_json = work_dir / "nk_refusal.json"
    want_usage = dep_file is not None or used_classes_json is not None
    kosabi_usage = (work_dir / "kosabi_usage.txt") if want_usage else None
    has_ksp_outputs = _dir_has_files(ksp_classes_res_dir)
    effective_argfile = work_dir / "kosabi.argfile"
    known_sources, known_source_archives = _build_kosabi_argfile(
        base_argfile=pathlib.Path(args.kosabi_argfile),
        dest_argfile=effective_argfile,
        scratch_output_jar=scratch_jar,
        refusal_json_path=refusal_json,
        usage_report_path=kosabi_usage,
        extra_sources=extra_sources,
        prepend_classpath_dir=ksp_classes_res_dir if has_ksp_outputs else None,
        extra_output_dir=ksp_classes_res_dir if has_ksp_outputs else None,
    )
    declared_classpath = _collect_argfile_classpath(effective_argfile, project_root)
    if args.ksp2_classpath_file:
        for line in _read_lines(pathlib.Path(args.ksp2_classpath_file)):
            rel = _relativize_to_root(line, project_root)
            if rel is not None:
                declared_classpath.add(rel)
    declared_cp_opt: Optional[Set[str]] = declared_classpath or None

    timeout_s: Optional[float] = (
        args.kosabi_timeout_ms / 1000.0 if args.kosabi_timeout_ms > 0 else None
    )
    kosabi_cmd = _read_json_list(pathlib.Path(args.kosabi_cmd_file)) + [
        f"@{effective_argfile}"
    ]
    try:
        proc = subprocess.run(
            kosabi_cmd,
            stderr=subprocess.PIPE,
            text=True,
            timeout=timeout_s,
            check=False,
        )
    except subprocess.TimeoutExpired:
        reason = f"rokoko-kosabi timed out after {args.kosabi_timeout_ms} ms"
        if fallback_cmd is not None and args.fallback_on_timeout:
            return _run_fallback(
                fallback_cmd_file=fallback_cmd,
                fallback_env_file=fallback_env,
                work_dir=work_dir,
                project_root=project_root,
                output_jar=output_jar,
                output_dir=output_dir,
                dep_file=dep_file,
                used_classes_json=used_classes_json,
                jar_to_jar_dir_map=jar_to_jar_dir_map,
                declared_classpath=declared_cp_opt,
                fallback_reason=reason,
            )
        print(f"kosabi_runner: {reason}", file=sys.stderr)
        return TIMEOUT_EXIT_CODE

    stderr_text = proc.stderr or ""
    if proc.returncode != 0:
        recoverable_frontend = (
            proc.returncode == 1
            and args.fallback_on_frontend_error
            and _is_recoverable_compile_error(
                stderr_text, known_sources, known_source_archives
            )
        )
        if fallback_cmd is not None and (
            proc.returncode in fallback_codes or recoverable_frontend
        ):
            refusal = _read_refusal_summary(refusal_json)
            reason = f"rokoko-kosabi exit {proc.returncode}" + (
                f" ({refusal})" if refusal else ""
            )
            return _run_fallback(
                fallback_cmd_file=fallback_cmd,
                fallback_env_file=fallback_env,
                work_dir=work_dir,
                project_root=project_root,
                output_jar=output_jar,
                output_dir=output_dir,
                dep_file=dep_file,
                used_classes_json=used_classes_json,
                jar_to_jar_dir_map=jar_to_jar_dir_map,
                declared_classpath=declared_cp_opt,
                fallback_reason=reason,
            )
        if stderr_text:
            sys.stderr.write(stderr_text)
        return _normalize_exit_code(proc.returncode)

    if stderr_text:
        sys.stderr.write(stderr_text)
    return _validate_and_promote_nk_outputs(
        nk_out_dir=nk_out_dir,
        scratch_jar=scratch_jar,
        kosabi_usage=kosabi_usage,
        report_paths=report_paths,
        jar_to_jar_dir_map=jar_to_jar_dir_map,
        declared_classpath=declared_cp_opt,
        project_root=project_root,
        output_jar=output_jar,
        output_dir=output_dir,
        dep_file=dep_file,
        used_classes_json=used_classes_json,
        native_absence_guards=args.prepared_ksp2_sources is not None,
    )


def _validate_and_promote_nk_outputs(
    nk_out_dir: pathlib.Path,
    scratch_jar: pathlib.Path,
    kosabi_usage: Optional[pathlib.Path],
    report_paths: List[pathlib.Path],
    jar_to_jar_dir_map: Optional[pathlib.Path],
    declared_classpath: Optional[Set[str]],
    project_root: pathlib.Path,
    output_jar: pathlib.Path,
    output_dir: Optional[pathlib.Path],
    dep_file: Optional[pathlib.Path],
    used_classes_json: Optional[pathlib.Path],
    native_absence_guards: bool = False,
) -> int:
    try:
        _validate_jar(scratch_jar)
    except (ValueError, OSError) as exc:
        print(
            f"kosabi_runner: rokoko-kosabi exited 0 with invalid jar: {exc}",
            file=sys.stderr,
        )
        return 2

    if kosabi_usage is not None:
        if not kosabi_usage.is_file():
            print(
                f"kosabi_runner: expected class-usage report at {kosabi_usage} "
                "when dep-file or used-classes-json is requested",
                file=sys.stderr,
            )
            return 2
        report_paths.append(kosabi_usage)

    scratch_dir = (nk_out_dir / "abi_dir") if output_dir is not None else None
    scratch_dep = (nk_out_dir / "dep-file.txt") if dep_file is not None else None
    scratch_used_json = (
        (nk_out_dir / "used-classes.json") if used_classes_json is not None else None
    )
    try:
        if scratch_dir is not None:
            _explode_jar_to_dir(scratch_jar, scratch_dir, validated=True)
        if dep_file is not None or used_classes_json is not None:
            write_dep_file(
                report_paths=report_paths,
                jar_to_jar_dir_map_path=jar_to_jar_dir_map,
                dep_file_output=scratch_dep,
                used_classes_json_output=scratch_used_json,
                project_root=project_root,
                declared_classpath=declared_classpath if declared_classpath else None,
                native_absence_guards=native_absence_guards,
            )
        file_pairs: List[Tuple[pathlib.Path, pathlib.Path]] = [
            (scratch_jar, output_jar)
        ]
        if scratch_dep is not None and dep_file is not None:
            file_pairs.append((scratch_dep, dep_file))
        if scratch_used_json is not None and used_classes_json is not None:
            file_pairs.append((scratch_used_json, used_classes_json))
        dir_pair = (
            (scratch_dir, output_dir)
            if scratch_dir is not None and output_dir is not None
            else None
        )
        _publish_staged_outputs(file_pairs, dir_pair)
    except (ValueError, OSError) as exc:
        _cleanup_partial_outputs([output_jar, output_dir, dep_file, used_classes_json])
        print(
            f"kosabi_runner: failed validating or publishing rokoko-kosabi outputs: {exc}",
            file=sys.stderr,
        )
        return 2
    return 0


def _collect_proto_declared_inputs(
    proto_data: Any, project_root: pathlib.Path
) -> Set[str]:
    """Extracts declared classpath/bootclasspath/stdlib inputs from a kotlincd proto JSON."""
    declared: Set[str] = set()
    if not isinstance(proto_data, dict):
        return declared
    bc = proto_data.get("buildCommand")
    if not isinstance(bc, dict):
        return declared

    def _add(val: Any) -> None:
        if isinstance(val, str) and val.strip():
            rel = _relativize_to_root(val.strip(), project_root)
            if rel is not None:
                declared.add(rel)
        elif isinstance(val, list):
            for item in val:
                _add(item)

    base = bc.get("baseJarCommand")
    if isinstance(base, dict):
        for key in (
            "compileTimeClasspathPaths",
            "compileTimeClasspathAbiAndDirPaths",
            "compileTimeClasspathSnapshotPaths",
        ):
            _add(base.get(key))
    extra = bc.get("kotlinExtraParams")
    if isinstance(extra, dict):
        for key in (
            "extraClassPaths",
            "extraClassPathSnapshots",
            "standardLibraryClassPath",
            "annotationProcessingClassPath",
            "friendPaths",
            "applicabilityClasspath",
        ):
            _add(extra.get(key))
    return declared


def _build_allowed_input_set(
    project_root: pathlib.Path,
    *sources: Optional[Set[str]],
) -> Optional[Set[str]]:
    raw_allowed: Set[str] = set()
    has_source = False
    for src in sources:
        if src is not None:
            has_source = True
            raw_allowed.update(src)
    if not has_source:
        return None
    return _expand_with_resolved_aliases(raw_allowed, project_root)


def _validate_fallback_dep_file(
    dep_file: pathlib.Path,
    jar_to_jar_dir_map: Optional[pathlib.Path],
    declared_classpath: Optional[Set[str]],
    proto_declared_inputs: Optional[Set[str]],
    project_root: pathlib.Path,
) -> None:
    if not dep_file.is_file() or dep_file.is_symlink():
        raise ValueError(f"missing dep-file at {dep_file}")
    jar_to_jar_dir, declared_jars = _read_jar_to_jar_dir_map(jar_to_jar_dir_map)
    known_dirs = sorted(set(jar_to_jar_dir.values()))
    dir_to_jar = {d: j for j, d in jar_to_jar_dir.items()}
    allowed_files = _build_allowed_input_set(
        project_root, declared_jars, declared_classpath, proto_declared_inputs
    )

    for raw_line in dep_file.read_text(encoding="utf-8").splitlines():
        line = raw_line.strip()
        if not line:
            continue
        safe_line = _validate_safe_rel_path(line, str(dep_file))
        if allowed_files is None and not known_dirs:
            # Compatibility mode for standalone/direct callers that supply no input
            # inventory; Buck serving actions always pass jar_to_jar_dir_map + argfile/proto.
            continue
        if allowed_files is not None and safe_line in allowed_files:
            continue
        matched_dir = next(
            (d for d in known_dirs if safe_line.startswith(f"{d}/")), None
        )
        if matched_dir is None:
            raise ValueError(
                f"fallback dep-file references undeclared input: {safe_line!r}"
            )
        dir_path = project_root / matched_dir
        mapped_jar = dir_to_jar.get(matched_dir)
        verify_entries = dir_path.exists() or (
            mapped_jar is not None and (project_root / mapped_jar).exists()
        )
        if verify_entries and not dir_path.is_dir():
            raise ValueError(
                f"fallback dep-file mapped abi_dir does not exist: {matched_dir!r}"
            )
        if verify_entries and not (project_root / safe_line).is_file():
            raise ValueError(
                f"fallback dep-file references missing abi_dir entry: {safe_line!r}"
            )


def _validate_fallback_used_classes_json(used_classes_json: pathlib.Path) -> None:
    if not used_classes_json.is_file() or used_classes_json.is_symlink():
        raise ValueError(f"missing used-classes.json at {used_classes_json}")
    data = json.loads(used_classes_json.read_text(encoding="utf-8"))
    if not isinstance(data, dict):
        raise ValueError(
            f"expected JSON object in used-classes.json at {used_classes_json}"
        )
    for jar_key, class_list in data.items():
        if not isinstance(jar_key, str) or not jar_key:
            raise ValueError(f"invalid jar key in {used_classes_json}: {jar_key!r}")
        if not isinstance(class_list, list):
            raise ValueError(
                f"expected list of class paths for {jar_key!r} in {used_classes_json}"
            )
        for cls in class_list:
            if not isinstance(cls, str):
                raise ValueError(
                    f"non-string class path for {jar_key!r} in {used_classes_json}"
                )
            _validate_safe_rel_path(cls, str(used_classes_json))


def _rewrite_json_strings(obj: Any, rewrites: Dict[str, str]) -> Any:
    if isinstance(obj, str):
        return rewrites.get(obj, obj)
    if isinstance(obj, list):
        return [_rewrite_json_strings(item, rewrites) for item in obj]
    if isinstance(obj, dict):
        return {k: _rewrite_json_strings(v, rewrites) for k, v in obj.items()}
    return obj


def _format_stage_path(
    staged: pathlib.Path,
    template: pathlib.Path,
    project_root: pathlib.Path,
) -> str:
    if template.is_absolute():
        return str(staged.resolve())
    return os.path.relpath(staged, project_root).replace("\\", "/")


def _stage_fallback_command(
    cmd: List[str],
    fb_stage: pathlib.Path,
    project_root: pathlib.Path,
    output_jar: pathlib.Path,
    output_dir: Optional[pathlib.Path],
    dep_file: Optional[pathlib.Path],
    used_classes_json: Optional[pathlib.Path],
    staged_jar: pathlib.Path,
    staged_dir: Optional[pathlib.Path],
    staged_dep: Optional[pathlib.Path],
    staged_used_json: Optional[pathlib.Path],
) -> Tuple[List[str], Set[str]]:
    """Remaps placeholders and kotlincd `--command-file` output paths into `fb_stage`."""
    jar_str = _format_stage_path(staged_jar, output_jar, project_root)
    dir_str = (
        _format_stage_path(staged_dir, output_dir, project_root)
        if staged_dir is not None and output_dir is not None
        else ""
    )
    dep_str = (
        _format_stage_path(staged_dep, dep_file, project_root)
        if staged_dep is not None and dep_file is not None
        else ""
    )
    used_str = (
        _format_stage_path(staged_used_json, used_classes_json, project_root)
        if staged_used_json is not None and used_classes_json is not None
        else ""
    )
    placeholders = {
        "__KOSABI_OUTPUT_JAR__": jar_str,
        "__KOSABI_OUTPUT_DIR__": dir_str,
        "__KOSABI_DEP_FILE__": dep_str,
        "__KOSABI_USED_CLASSES_JSON__": used_str,
    }
    staged_cmd = list(cmd)
    for placeholder, value in placeholders.items():
        staged_cmd = [token.replace(placeholder, value) for token in staged_cmd]

    path_rewrites: Dict[str, str] = {}
    staged_jar_dir_str = _format_stage_path(staged_jar.parent, output_jar, project_root)
    for final_p, staged_s in [
        (output_jar, jar_str),
        (output_jar.parent, staged_jar_dir_str),
        (output_dir, dir_str),
        (dep_file, dep_str),
        (used_classes_json, used_str),
    ]:
        if final_p is not None and staged_s:
            path_rewrites[str(final_p)] = staged_s
            path_rewrites[os.path.normpath(str(final_p)).replace("\\", "/")] = staged_s
    for sidecar in ("used-classes.json", "kotlin-used-classes.json"):
        final_sidecar = output_jar.parent / sidecar
        staged_sidecar = _format_stage_path(
            staged_jar.parent / sidecar, output_jar, project_root
        )
        path_rewrites.setdefault(str(final_sidecar), staged_sidecar)
        path_rewrites.setdefault(
            os.path.normpath(str(final_sidecar)).replace("\\", "/"), staged_sidecar
        )

    proto_declared_inputs: Set[str] = set()
    for idx, tok in enumerate(staged_cmd):
        if tok == "--command-file" and idx + 1 < len(staged_cmd):
            proto_src = pathlib.Path(staged_cmd[idx + 1])
            if proto_src.is_file():
                proto_data = json.loads(proto_src.read_text(encoding="utf-8"))
                proto_declared_inputs.update(
                    _collect_proto_declared_inputs(proto_data, project_root)
                )
                rewritten = _rewrite_json_strings(proto_data, path_rewrites)
                staged_proto = fb_stage / "jar_command.proto.json"
                staged_proto.write_text(json.dumps(rewritten), encoding="utf-8")
                staged_cmd[idx + 1] = _format_stage_path(
                    staged_proto, proto_src, project_root
                )
    return staged_cmd, proto_declared_inputs


def _validate_and_publish_fallback_outputs(
    staged_jar: pathlib.Path,
    staged_dir: Optional[pathlib.Path],
    staged_dep: Optional[pathlib.Path],
    staged_used_json: Optional[pathlib.Path],
    output_jar: pathlib.Path,
    output_dir: Optional[pathlib.Path],
    dep_file: Optional[pathlib.Path],
    used_classes_json: Optional[pathlib.Path],
    jar_to_jar_dir_map: Optional[pathlib.Path],
    declared_classpath: Optional[Set[str]],
    proto_declared_inputs: Optional[Set[str]],
    project_root: pathlib.Path,
) -> None:
    _validate_jar(staged_jar)
    if staged_dir is not None:
        if not staged_dir.exists():
            _explode_jar_to_dir(staged_jar, staged_dir, validated=True)
        else:
            _verify_dir_matches_jar(staged_dir, staged_jar)
    if staged_dep is not None:
        _validate_fallback_dep_file(
            staged_dep,
            jar_to_jar_dir_map,
            declared_classpath,
            proto_declared_inputs,
            project_root,
        )
    if staged_used_json is not None:
        _validate_fallback_used_classes_json(staged_used_json)

    file_pairs: List[Tuple[pathlib.Path, pathlib.Path]] = [(staged_jar, output_jar)]
    if staged_dep is not None and dep_file is not None:
        file_pairs.append((staged_dep, dep_file))
    if staged_used_json is not None and used_classes_json is not None:
        file_pairs.append((staged_used_json, used_classes_json))
    dir_pair = (
        (staged_dir, output_dir)
        if staged_dir is not None and output_dir is not None
        else None
    )
    _publish_staged_outputs(file_pairs, dir_pair)


def _read_prepared_ksp2(
    args: argparse.Namespace, work_dir: pathlib.Path
) -> tuple[list[str], pathlib.Path]:
    sources = pathlib.Path(args.prepared_ksp2_sources)
    classes = pathlib.Path(args.prepared_ksp2_classes)
    usage = pathlib.Path(args.prepared_ksp2_usage)
    if not sources.is_file() or not classes.is_dir() or not usage.is_file():
        raise ValueError(
            "missing prepared KSP2 sources, classes/resources, or usage output"
        )
    # The KSP report is a full-digest input, not a source of native dep-file paths.
    return _extract_generated_sources(sources, work_dir / "ksp_extracted_srcs"), classes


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
    stubgen_fallback_codes = _parse_exit_codes(args.stubgen_fallback_exit_codes)
    ksp2_fallback_codes = _parse_exit_codes(args.ksp2_fallback_exit_codes)

    output_jar.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(
        prefix=".kosabi_runner_", dir=output_jar.parent
    ) as tmp_str:
        work_dir = pathlib.Path(tmp_str)
        report_paths: List[pathlib.Path] = []
        extra_sources: List[str] = []
        ksp_classes_res_dir = work_dir / "ksp_classes_and_resources"
        stubs_dir: Optional[pathlib.Path] = None

        if args.prepared_ksp2_sources:
            try:
                extra_sources, ksp_classes_res_dir = _read_prepared_ksp2(args, work_dir)
            except (ValueError, OSError) as exc:
                sys.stderr.write(
                    f"kosabi_runner: invalid prepared KSP2 handoff: {exc}\n"
                )
                return 2

        if args.stubgen_cmd_file:
            stubs_dir = work_dir / "stubs"
            rc = _run_stubgen_stage(pathlib.Path(args.stubgen_cmd_file), stubs_dir)
            if rc != 0:
                return _maybe_fallback(
                    rc=rc,
                    fallback_cmd_file=fallback_cmd,
                    fallback_env_file=fallback_env,
                    fallback_codes=stubgen_fallback_codes,
                    work_dir=work_dir,
                    project_root=project_root,
                    output_jar=output_jar,
                    output_dir=output_dir,
                    dep_file=dep_file,
                    used_classes_json=used_classes_json,
                    jar_to_jar_dir_map=jar_to_jar_dir_map,
                    reason=f"stubgen exit {rc}",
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
                    rc=rc,
                    fallback_cmd_file=fallback_cmd,
                    fallback_env_file=fallback_env,
                    fallback_codes=ksp2_fallback_codes,
                    work_dir=work_dir,
                    project_root=project_root,
                    output_jar=output_jar,
                    output_dir=output_dir,
                    dep_file=dep_file,
                    used_classes_json=used_classes_json,
                    jar_to_jar_dir_map=jar_to_jar_dir_map,
                    reason=f"ksp2 exit {rc}",
                )
            if ksp_usage is not None:
                report_paths.append(ksp_usage)

        return _run_kosabi_and_promote(
            args=args,
            work_dir=work_dir,
            project_root=project_root,
            output_jar=output_jar,
            output_dir=output_dir,
            dep_file=dep_file,
            used_classes_json=used_classes_json,
            jar_to_jar_dir_map=jar_to_jar_dir_map,
            fallback_cmd=fallback_cmd,
            fallback_env=fallback_env,
            fallback_codes=fallback_codes,
            report_paths=report_paths,
            extra_sources=extra_sources,
            ksp_classes_res_dir=ksp_classes_res_dir,
        )


def _run_fallback(
    fallback_cmd_file: pathlib.Path,
    fallback_env_file: Optional[pathlib.Path],
    work_dir: pathlib.Path,
    project_root: pathlib.Path,
    output_jar: pathlib.Path,
    output_dir: Optional[pathlib.Path],
    dep_file: Optional[pathlib.Path],
    used_classes_json: Optional[pathlib.Path],
    jar_to_jar_dir_map: Optional[pathlib.Path] = None,
    declared_classpath: Optional[Set[str]] = None,
    fallback_reason: str = "",
) -> int:
    all_outputs = [output_jar, output_dir, dep_file, used_classes_json]
    _cleanup_partial_outputs(all_outputs)
    fb_stage = work_dir / "fb_stage"
    staged_jar_dir = fb_stage / "jar_dir"
    staged_jar_dir.mkdir(parents=True, exist_ok=True)
    staged_jar = staged_jar_dir / output_jar.name
    staged_dir = (fb_stage / "abi_dir") if output_dir is not None else None
    staged_dep = (staged_jar_dir / "dep-file.txt") if dep_file is not None else None
    staged_used_json = (
        (fb_stage / "used-classes.json") if used_classes_json is not None else None
    )

    cmd, proto_declared_inputs = _stage_fallback_command(
        cmd=_read_json_list(fallback_cmd_file),
        fb_stage=fb_stage,
        project_root=project_root,
        output_jar=output_jar,
        output_dir=output_dir,
        dep_file=dep_file,
        used_classes_json=used_classes_json,
        staged_jar=staged_jar,
        staged_dir=staged_dir,
        staged_dep=staged_dep,
        staged_used_json=staged_used_json,
    )
    env = os.environ.copy()
    if fallback_env_file is not None:
        env.update(_read_json_dict(fallback_env_file))
    rc = subprocess.run(cmd, env=env, check=False).returncode
    if rc != 0:
        _cleanup_partial_outputs(all_outputs)
        if fallback_reason:
            print(
                f"kosabi_runner: fallback failed (exit {rc}) after {fallback_reason}",
                file=sys.stderr,
            )
        return _normalize_exit_code(rc)
    try:
        _validate_and_publish_fallback_outputs(
            staged_jar=staged_jar,
            staged_dir=staged_dir,
            staged_dep=staged_dep,
            staged_used_json=staged_used_json,
            output_jar=output_jar,
            output_dir=output_dir,
            dep_file=dep_file,
            used_classes_json=used_classes_json,
            jar_to_jar_dir_map=jar_to_jar_dir_map,
            declared_classpath=declared_classpath,
            proto_declared_inputs=proto_declared_inputs or None,
            project_root=project_root,
        )
    except (ValueError, json.JSONDecodeError, OSError) as exc:
        _cleanup_partial_outputs(all_outputs)
        print(
            f"kosabi_runner: fallback command exited 0 with invalid outputs: {exc}",
            file=sys.stderr,
        )
        return 2
    if fallback_reason:
        print(
            f"kosabi_runner: served via fallback after {fallback_reason}",
            file=sys.stderr,
        )
    return 0


if __name__ == "__main__":
    sys.exit(run(sys.argv[1:]))

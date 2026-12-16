# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is dual-licensed under either the MIT license found in the
# LICENSE-MIT file in the root directory of this source tree or the Apache
# License, Version 2.0 found in the LICENSE-APACHE file in the root directory
# of this source tree. You may select, at your option, one of the
# above-listed licenses.

from __future__ import annotations

import hashlib
import json
import tempfile
import unittest
from pathlib import Path

from buck2.tools.maven_to_buck import maven_to_buck as m

REPO = "https://repo.example"


def pom(group: str, artifact: str, version: str, body: str = "", packaging: str = "jar") -> str:
    return (
        '<project xmlns="http://maven.apache.org/POM/4.0.0">'
        f"<groupId>{group}</groupId><artifactId>{artifact}</artifactId><version>{version}</version>"
        f"<packaging>{packaging}</packaging>{body}</project>"
    )


def dep(group: str, artifact: str, version: str = "", extra: str = "") -> str:
    v = f"<version>{version}</version>" if version else ""
    return f"<dependency><groupId>{group}</groupId><artifactId>{artifact}</artifactId>{v}{extra}</dependency>"


def deps(*items: str) -> str:
    return "<dependencies>" + "".join(items) + "</dependencies>"


class FakeRepo:
    """A Maven repository in a dict: POMs and artifacts, with `.sha1` files for the artifacts."""

    def __init__(self) -> None:
        self.files: dict[str, bytes] = {}

    def add(self, group: str, artifact: str, version: str, pom_xml: str, ext: str = "jar", sources: bool = False) -> None:
        base = f"{REPO}/{group.replace('.', '/')}/{artifact}/{version}/{artifact}-{version}"
        self.files[base + ".pom"] = pom_xml.encode()
        if ext:
            data = f"{artifact}-{version}.{ext}".encode()
            self.files[f"{base}.{ext}"] = data
            self.files[f"{base}.{ext}.sha1"] = hashlib.sha1(data).hexdigest().encode() + b"  file\n"
        if sources:
            self.files[f"{base}-sources.jar.sha1"] = b"0" * 40

    def fetch(self, url: str) -> bytes | None:
        return self.files.get(url)

    def resolve(self, *roots: str) -> dict[m.GA, m.Resolved]:
        repos = m.Repos([REPO], self.fetch)
        return m.resolve([coords(r) for r in roots], m.PomReader(repos))


def coords(s: str) -> tuple[str, str, str]:
    g, a, v = s.split(":")
    return (g, a, v)


def versions(graph: dict[m.GA, m.Resolved]) -> dict[str, str]:
    return {f"{g}:{a}": r.version for (g, a), r in graph.items()}


class VersionTest(unittest.TestCase):
    def test_compare(self) -> None:
        ordered = ["1.0-alpha01", "1.0-beta02", "1.0-rc01", "1.0", "1.0.1", "1.9", "1.10", "2.0"]
        for lo, hi in zip(ordered, ordered[1:]):
            self.assertEqual(m.compare_versions(lo, hi), -1, f"{lo} < {hi}")
            self.assertEqual(m.compare_versions(hi, lo), 1, f"{hi} > {lo}")
        self.assertEqual(m.compare_versions("1.0", "1.0.0"), 0)

    def test_in_range(self) -> None:
        self.assertTrue(m.in_range("1.5", "[1.0,2.0)"))
        self.assertTrue(m.in_range("1.0", "[1.0,2.0)"))
        self.assertFalse(m.in_range("2.0", "[1.0,2.0)"))
        self.assertFalse(m.in_range("1.0", "(1.0,)"))
        self.assertTrue(m.in_range("3.0", "[1.0,)"))


class ResolveTest(unittest.TestCase):
    def test_highest_version_wins(self) -> None:
        r = FakeRepo()
        r.add("g", "app", "1", pom("g", "app", "1", deps(dep("g", "a", "1"), dep("g", "b", "1"))))
        r.add("g", "a", "1", pom("g", "a", "1", deps(dep("g", "c", "1.0"))))
        r.add("g", "b", "1", pom("g", "b", "1", deps(dep("g", "c", "2.0"))))
        r.add("g", "c", "1.0", pom("g", "c", "1.0", deps(dep("g", "old-only", "1"))))
        r.add("g", "c", "2.0", pom("g", "c", "2.0"))
        r.add("g", "old-only", "1", pom("g", "old-only", "1"))
        graph = r.resolve("g:app:1")
        self.assertEqual(versions(graph)["g:c"], "2.0")
        self.assertNotIn(("g", "old-only"), graph, "only the losing version of c asked for it")

    def test_skips_test_provided_and_optional(self) -> None:
        r = FakeRepo()
        body = deps(
            dep("g", "t", "1", "<scope>test</scope>"),
            dep("g", "p", "1", "<scope>provided</scope>"),
            dep("g", "o", "1", "<optional>true</optional>"),
            dep("g", "rt", "1", "<scope>runtime</scope>"),
        )
        r.add("g", "app", "1", pom("g", "app", "1", body))
        r.add("g", "rt", "1", pom("g", "rt", "1"))
        graph = r.resolve("g:app:1")
        self.assertEqual(sorted(versions(graph)), ["g:app", "g:rt"])
        self.assertEqual(graph[("g", "app")].runtime_deps, [("g", "rt")])

    def test_exclusions(self) -> None:
        r = FakeRepo()
        exclusion = "<exclusions><exclusion><groupId>g</groupId><artifactId>c</artifactId></exclusion></exclusions>"
        r.add("g", "app", "1", pom("g", "app", "1", deps(dep("g", "a", "1", exclusion))))
        r.add("g", "a", "1", pom("g", "a", "1", deps(dep("g", "c", "1"))))
        graph = r.resolve("g:app:1")
        self.assertNotIn(("g", "c"), graph)

    def test_parent_properties_and_managed_versions(self) -> None:
        r = FakeRepo()
        parent_body = (
            "<properties><c.version>3.1</c.version></properties>"
            "<dependencyManagement>" + deps(dep("g", "c", "${c.version}")) + "</dependencyManagement>"
        )
        r.add("g", "parent", "7", pom("g", "parent", "7", parent_body, packaging="pom"), ext="")
        child = (
            '<project><parent><groupId>g</groupId><artifactId>parent</artifactId><version>7</version></parent>'
            "<artifactId>app</artifactId>" + deps(dep("g", "c"), dep("${project.groupId}", "d", "${project.version}")) + "</project>"
        )
        r.add("g", "app", "7", child)
        r.add("g", "c", "3.1", pom("g", "c", "3.1"))
        r.add("g", "d", "7", pom("g", "d", "7"))
        self.assertEqual(versions(r.resolve("g:app:7")), {"g:app": "7", "g:c": "3.1", "g:d": "7"})

    def test_bom_import(self) -> None:
        r = FakeRepo()
        r.add("g", "bom", "1", pom("g", "bom", "1", "<dependencyManagement>" + deps(dep("g", "c", "4")) + "</dependencyManagement>", "pom"), ext="")
        body = "<dependencyManagement>" + deps(dep("g", "bom", "1", "<type>pom</type><scope>import</scope>")) + "</dependencyManagement>"
        r.add("g", "app", "1", pom("g", "app", "1", body + deps(dep("g", "c"))))
        r.add("g", "c", "4", pom("g", "c", "4"))
        self.assertEqual(versions(r.resolve("g:app:1"))["g:c"], "4")

    def test_constraints_raise_versions_already_in_the_graph(self) -> None:
        r = FakeRepo()
        constraint = "<dependencyManagement>" + deps(dep("g", "ktx", "1.4")) + "</dependencyManagement>"
        r.add("g", "app", "1", pom("g", "app", "1", deps(dep("g", "lib", "1.4"), dep("g", "ktx", "1.2"))))
        r.add("g", "lib", "1.4", pom("g", "lib", "1.4", constraint))
        r.add("g", "ktx", "1.2", pom("g", "ktx", "1.2"))
        r.add("g", "ktx", "1.4", pom("g", "ktx", "1.4"))
        graph = r.resolve("g:app:1")
        self.assertEqual(versions(graph)["g:ktx"], "1.4", "lib 1.4's constraint should raise ktx")

    def test_constraints_do_not_add_artifacts(self) -> None:
        r = FakeRepo()
        constraint = "<dependencyManagement>" + deps(dep("g", "other", "9")) + "</dependencyManagement>"
        r.add("g", "app", "1", pom("g", "app", "1", constraint))
        self.assertEqual(list(versions(r.resolve("g:app:1"))), ["g:app"])

    def test_version_range(self) -> None:
        r = FakeRepo()
        r.add("g", "app", "1", pom("g", "app", "1", deps(dep("g", "c", "[1.0,2.0)"))))
        r.files[f"{REPO}/g/c/maven-metadata.xml"] = b"<metadata><versioning><versions><version>1.0</version><version>1.5</version><version>2.0</version></versions></versioning></metadata>"
        r.add("g", "c", "1.5", pom("g", "c", "1.5"))
        self.assertEqual(versions(r.resolve("g:app:1"))["g:c"], "1.5")


class RenderTest(unittest.TestCase):
    def render(self, r: FakeRepo, root: str) -> str:
        repos = m.Repos([REPO], r.fetch)
        graph = m.resolve([coords(root)], m.PomReader(repos))
        g, a, _ = root.split(":")
        return m.render(graph[(g, a)], repos, "//libs", "deps.txt")

    def test_aar_with_sources_and_deps(self) -> None:
        r = FakeRepo()
        r.add("com.x", "ui", "2", pom("com.x", "ui", "2", deps(dep("com.x", "core", "2")), "aar"), ext="aar", sources=True)
        r.add("com.x", "core", "2", pom("com.x", "core", "2"))
        text = self.render(r, "com.x:ui:2")
        self.assertTrue(text.startswith("# @generated by buck2/tools/maven_to_buck. Edit deps.txt"))
        self.assertIn(f'url = "mvn:{REPO}:com.x:ui:aar:2"', text)
        self.assertIn(f'sha1 = "{hashlib.sha1(b"ui-2.aar").hexdigest()}"', text)
        self.assertIn(f'url = "mvn:{REPO}:com.x:ui:src:2"', text)
        self.assertIn('android_prebuilt_aar(\n    name = "ui",\n    aar = ":ui-remote",\n    source_jar = ":ui-sources-remote",', text)
        self.assertIn('"//libs/com/x/core:core",', text)

    def test_jar_without_sources(self) -> None:
        r = FakeRepo()
        r.add("g", "c", "1", pom("g", "c", "1"))
        text = self.render(r, "g:c:1")
        self.assertIn('prebuilt_jar(\n    name = "c",\n    binary_jar = ":c-remote",\n    visibility', text)
        self.assertNotIn("sources", text)
        self.assertNotIn("deps", text.split("prebuilt_jar(")[1])

    def test_pom_only_artifact_exports_its_deps(self) -> None:
        r = FakeRepo()
        r.add("g", "kmp", "1", pom("g", "kmp", "1", deps(dep("g", "kmp-jvm", "1")), "pom"), ext="")
        r.add("g", "kmp-jvm", "1", pom("g", "kmp-jvm", "1"))
        text = self.render(r, "g:kmp:1")
        self.assertIn('java_library(\n    name = "kmp",', text)
        self.assertIn('exported_deps = [\n        "//libs/g/kmp-jvm:kmp-jvm",', text)

    def test_apk_is_a_file(self) -> None:
        r = FakeRepo()
        r.add("g", "orchestrator", "1", pom("g", "orchestrator", "1", packaging="apk"), ext="apk")
        text = self.render(r, "g:orchestrator:1")
        self.assertIn(
            'remote_file(\n    name = "orchestrator",\n    out = "orchestrator-1.apk",\n'
            f'    sha1 = "{hashlib.sha1(b"orchestrator-1.apk").hexdigest()}",\n'
            f'    url = "mvn:{REPO}:g:orchestrator:apk:1",\n    visibility = ["PUBLIC"],\n)\n',
            text,
        )
        self.assertNotIn("prebuilt", text)


class PlatformTest(unittest.TestCase):
    def setUp(self) -> None:
        self.repo = FakeRepo()
        managed = "<dependencyManagement>" + deps(dep("g", "c", "4"), dep("g", "d", "2")) + "</dependencyManagement>"
        self.repo.add("g", "bom", "1", pom("g", "bom", "1", managed, "pom"), ext="")
        self.repo.add("g", "app", "1", pom("g", "app", "1", deps(dep("g", "c", "3"))))
        self.repo.add("g", "new", "1", pom("g", "new", "1", deps(dep("g", "c", "5"))))
        for v in ("3", "4", "5"):
            self.repo.add("g", "c", v, pom("g", "c", v))
        self.repo.add("g", "d", "2", pom("g", "d", "2"))
        self.reader = m.PomReader(m.Repos([REPO], self.repo.fetch))

    def resolve(self, *roots: tuple[str, str, str]) -> dict[str, str]:
        libraries, platform = m.split_platforms(list(roots), self.reader)
        return versions(m.resolve(libraries, self.reader, platform))

    def test_bom_versions_libraries_and_raises_their_dependencies(self) -> None:
        libraries, _ = m.split_platforms([("g", "bom", "1"), ("g", "app", "1"), ("g", "d", "")], self.reader)
        self.assertEqual(libraries, [("g", "app", "1"), ("g", "d", "2")])
        self.assertEqual(self.resolve(("g", "bom", "1"), ("g", "app", "1"), ("g", "d", "")), {"g:app": "1", "g:c": "4", "g:d": "2"})

    def test_bom_does_not_lower_versions(self) -> None:
        self.assertEqual(self.resolve(("g", "bom", "1"), ("g", "new", "1"))["g:c"], "5")

    def test_library_without_version_needs_a_bom(self) -> None:
        with self.assertRaises(SystemExit):
            m.split_platforms([("g", "app", "1"), ("g", "d", "")], self.reader)


class MultiplatformTest(unittest.TestCase):
    def setUp(self) -> None:
        self.repo = FakeRepo()
        # A Kotlin Multiplatform library: its POM names the JVM module, its module metadata both.
        self.repo.add("g", "kmp", "1", pom("g", "kmp", "1", deps(dep("g", "kmp-jvm", "1"))))
        self.module("kmp", variants={"androidJvm": "kmp-android", "jvm": "kmp-jvm", "native": "kmp-linuxx64"})
        self.repo.add("g", "kmp-android", "1", pom("g", "kmp-android", "1", deps(dep("g", "core", "1")), "aar"), ext="aar")
        self.module("kmp-android", component="kmp")
        self.repo.add("g", "kmp-jvm", "1", pom("g", "kmp-jvm", "1"))
        self.module("kmp-jvm", component="kmp")
        self.repo.add("g", "core", "1", pom("g", "core", "1"))
        # A JVM-only library, and a module whose POM names the other library's JVM module.
        self.repo.add("g", "io", "1", pom("g", "io", "1", deps(dep("g", "io-jvm", "1"))))
        self.module("io", variants={"jvm": "io-jvm"})
        self.repo.add("g", "io-jvm", "1", pom("g", "io-jvm", "1", deps(dep("g", "kmp-jvm", "1"))))
        self.module("io-jvm", component="io")

    def module(self, artifact: str, variants: dict[str, str] | None = None, component: str | None = None) -> None:
        meta: dict[str, object] = {"component": {"group": "g", "module": artifact, "version": "1"}, "variants": []}
        if component:
            meta["component"] = {"url": f"../../{component}/1/{component}-1.module", "group": "g", "module": component, "version": "1"}
        for platform, target in (variants or {}).items():
            for usage in ("java-api", "java-runtime"):
                meta["variants"].append(
                    {
                        "name": f"{platform}-{usage}",
                        "attributes": {"org.gradle.category": "library", "org.gradle.usage": usage, "org.jetbrains.kotlin.platform.type": platform},
                        "available-at": {"url": f"../../{target}/1/{target}-1.module", "group": "g", "module": target, "version": "1"},
                    }
                )
        base = f"{REPO}/g/{artifact}/1/{artifact}-1"
        self.repo.files[base + ".module"] = json.dumps(meta).encode()
        self.repo.files[base + ".pom"] = self.repo.files[base + ".pom"].replace(b"<groupId>", b"<!-- do_not_remove: published-with-gradle-metadata --><groupId>", 1)

    def test_library_resolves_to_its_android_module(self) -> None:
        graph = self.repo.resolve("g:kmp:1")
        self.assertEqual(versions(graph), {"g:kmp": "1", "g:kmp-android": "1", "g:core": "1"})
        self.assertEqual(graph[("g", "kmp")].packaging, m.ALIAS)
        self.assertEqual(graph[("g", "kmp")].compile_deps, [("g", "kmp-android")])

    def test_jvm_module_named_by_a_pom_resolves_to_the_android_module(self) -> None:
        graph = self.repo.resolve("g:io:1")
        self.assertEqual(sorted(versions(graph)), ["g:core", "g:io", "g:io-jvm", "g:kmp-android", "g:kmp-jvm"])
        self.assertEqual(graph[("g", "kmp-jvm")].packaging, m.ALIAS)
        self.assertEqual(graph[("g", "io-jvm")].compile_deps, [("g", "kmp-android")])

    def test_platform_module_raises_the_version_of_its_library(self) -> None:
        # `old` asks for the library before it was multiplatform, `new` for its JVM module.
        self.repo.add("g", "kmp", "0", pom("g", "kmp", "0"))
        self.repo.add("g", "old", "1", pom("g", "old", "1", deps(dep("g", "kmp", "0"))))
        self.repo.add("g", "new", "1", pom("g", "new", "1", deps(dep("g", "kmp-jvm", "1"))))
        graph = self.repo.resolve("g:old:1", "g:new:1")
        self.assertEqual(graph[("g", "kmp")].version, "1")
        self.assertEqual(graph[("g", "old")].compile_deps, [("g", "kmp-android")])
        self.assertEqual(graph[("g", "new")].compile_deps, [("g", "kmp-android")])

    def test_metadata_is_read_only_when_the_pom_says_it_exists(self) -> None:
        fetched: list[str] = []

        def fetch(url: str) -> bytes | None:
            fetched.append(url)
            return self.repo.fetch(url)

        m.resolve([("g", "core", "1")], m.PomReader(m.Repos([REPO], fetch)))
        self.assertEqual([u for u in fetched if u.endswith(".module")], [])

    def test_alias_build_file(self) -> None:
        repos = m.Repos([REPO], self.repo.fetch)
        graph = m.resolve([("g", "kmp", "1")], m.PomReader(repos))
        text = m.render(graph[("g", "kmp")], repos, "//libs", "deps.txt")
        self.assertIn('alias(\n    name = "kmp",\n    actual = "//libs/g/kmp-android:kmp-android",', text)


class FilesTest(unittest.TestCase):
    def test_parse_deps_file(self) -> None:
        text = "# comment\n\ng:a:1  # trailing\ng:b:aar:2\ng:c\n"
        self.assertEqual(m.parse_deps_file(text), [("g", "a", "1"), ("g", "b", "2"), ("g", "c", "")])
        for bad in ("g\n", "g:a:\n", ":a:1\n", "g:a:b:c:d\n"):
            with self.assertRaises(SystemExit, msg=bad):
                m.parse_deps_file(bad)

    def test_parse_version_catalog(self) -> None:
        catalog = """
[versions]
core = "1.13.1"
room = { require = "2.6.1" }
kotlin = "2.1.0!!"

[libraries]
core = { module = "androidx.core:core-ktx", version.ref = "core" }
room = { group = "androidx.room", name = "room-runtime", version.ref = "room" }
stdlib = { module = "org.jetbrains.kotlin:kotlin-stdlib", version.ref = "kotlin" }
okhttp = "com.squareup.okhttp3:okhttp:4.12.0"
compose-bom = { module = "androidx.compose:compose-bom", version = "2025.01.00" }
material3 = { module = "androidx.compose.material3:material3" }
ui = "androidx.compose.ui:ui"
junit = { module = "junit:junit", version = { strictly = "4.13.2" } }

[bundles]
compose = ["material3", "ui"]

[plugins]
ksp = { id = "com.google.devtools.ksp", version = "2.1.0-1.0.29" }
"""
        self.assertEqual(
            m.parse_version_catalog(catalog),
            [
                ("androidx.core", "core-ktx", "1.13.1"),
                ("androidx.room", "room-runtime", "2.6.1"),
                ("org.jetbrains.kotlin", "kotlin-stdlib", "2.1.0"),
                ("com.squareup.okhttp3", "okhttp", "4.12.0"),
                ("androidx.compose", "compose-bom", "2025.01.00"),
                ("androidx.compose.material3", "material3", ""),
                ("androidx.compose.ui", "ui", ""),
                ("junit", "junit", "4.13.2"),
            ],
        )
        for bad in (
            '[libraries]\na = { module = "g:a", version.ref = "missing" }',
            '[libraries]\na = { module = "g" }',
            '[libraries]\na = "g"',
            "[libraries\n",
        ):
            with self.assertRaises(SystemExit, msg=bad):
                m.parse_version_catalog(bad)

    def test_read_roots_by_suffix(self) -> None:
        with tempfile.TemporaryDirectory() as d:
            toml, txt = Path(d) / "libs.versions.toml", Path(d) / "deps.txt"
            toml.write_text('[libraries]\na = "g:a:1"\n')
            txt.write_text("g:b:2\n")
            self.assertEqual(m.read_roots(toml), [("g", "a", "1")])
            self.assertEqual(m.read_roots(txt), [("g", "b", "2")])

    def test_write_and_prune(self) -> None:
        with tempfile.TemporaryDirectory() as d:
            out = Path(d)
            stale = out / "g" / "old" / "BUCK"
            stale.parent.mkdir(parents=True)
            stale.write_text(m.HEADER.format(deps="x", out="libs", package="//libs"))
            mine = out / "hand" / "BUCK"
            mine.parent.mkdir(parents=True)
            mine.write_text("# written by hand\n")
            self.assertEqual(m.write_buck_files({("g", "new"): "x\n"}, out, prune=False), (1, 1))
            self.assertTrue(stale.exists())
            self.assertEqual(m.write_buck_files({("g", "new"): "x\n"}, out, prune=True), (1, 1))
            self.assertFalse(stale.exists())
            self.assertTrue(mine.exists(), "files the tool did not write are never deleted")
            self.assertEqual((out / "g" / "new" / "BUCK").read_text(), "x\n")

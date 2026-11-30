# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is dual-licensed under either the MIT license found in the
# LICENSE-MIT file in the root directory of this source tree or the Apache
# License, Version 2.0 found in the LICENSE-APACHE file in the root directory
# of this source tree. You may select, at your option, one of the
# above-listed licenses.

"""Tests for merge_sequence.py."""

import re
import unittest

from android.tools.merge_sequence import (
    ApkModuleGraph,
    get_native_linkables_by_merge_sequence,
    Label,
    LinkableGraphNode,
    MergeSequenceGroupSpec,
)


def _node(target: str, deps: list) -> LinkableGraphNode:
    return LinkableGraphNode(
        raw_target=target,
        soname="lib.so",
        deps=[Label(d) for d in deps],
        can_be_asset=True,
        force_static=False,
        labels=[],
    )


class AssignNamesTest(unittest.TestCase):
    def _final_names(self) -> tuple:
        # `libfoo.so` splits into two libraries, because only `//:b` reaches module `m`,
        # and the second entry is named like the counter suffix the split produces.
        # `//:x` is blocklisted and keeps its own name.
        graph = {
            Label("//:a"): _node("//:a", []),
            Label("//:b"): _node("//:b", ["//:c"]),
            Label("//:c"): _node("//:c", []),
            Label("//:d"): _node("//:d", []),
            Label("//:x"): _node("//:x", []),
        }
        sequence = [
            MergeSequenceGroupSpec(("libfoo.so", ["^//:a$", "^//:b$"])),
            MergeSequenceGroupSpec(("libfoo_1.so", ["^//:d$", "^//:x$"])),
        ]
        modules = ApkModuleGraph(
            {"//:a": "dex", "//:b": "dex", "//:c": "m", "//:d": "dex", "//:x": "dex"}
        )
        node_data, names, _ = get_native_linkables_by_merge_sequence(
            graph, sequence, [re.compile("^//:x$")], modules, False
        )
        return {str(t): names[node_data[t].final_lib_key] for t in graph}, names

    def test_counter_suffix_never_collides_with_an_entry_name(self) -> None:
        final, names = self._final_names()
        self.assertEqual(len(set(names.values())), len(names))
        self.assertNotEqual(final["//:a"], final["//:d"])
        self.assertTrue(final["//:a"].startswith("libfoo"))
        self.assertTrue(final["//:d"].startswith("libfoo_1"))
        self.assertEqual(final["//:x"], "//:x")


class DebugOutputTest(unittest.TestCase):
    def test_entry_point_targets_are_listed_in_order(self) -> None:
        # `//:a` is the only dependent of the `//:x` targets, which merge into another library.
        deps = [f"//:x{i:02}" for i in range(40)]
        graph = {Label("//:a"): _node("//:a", deps)}
        graph.update({Label(d): _node(d, []) for d in deps})
        sequence = [
            MergeSequenceGroupSpec([("liba.so", ["^//:a$"]), ("libx.so", ["^//:x"])])
        ]
        modules = ApkModuleGraph({str(t): "dex" for t in graph})
        _, names, final_lib_graph = get_native_linkables_by_merge_sequence(
            graph, sequence, [], modules, False
        )
        entry_points = final_lib_graph.dump_entry_point_targets(names)
        self.assertEqual([v for v in entry_points.values() if v], [deps])

    def test_root_specs_are_listed_in_order(self) -> None:
        specs = [(f"lib{i:02}.so", ["^//:a$"]) for i in range(40)]
        graph = {Label("//:a"): _node("//:a", [])}
        node_data, _, _ = get_native_linkables_by_merge_sequence(
            graph,
            [MergeSequenceGroupSpec(specs)],
            [],
            ApkModuleGraph({"//:a": "dex"}),
            False,
        )
        self.assertEqual(
            node_data[Label("//:a")].debug()["could_be_root_for"],
            [name for name, _ in specs],
        )

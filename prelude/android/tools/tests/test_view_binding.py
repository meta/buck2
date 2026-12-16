# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is dual-licensed under either the MIT license found in the
# LICENSE-MIT file in the root directory of this source tree or the Apache
# License, Version 2.0 found in the LICENSE-APACHE file in the root directory
# of this source tree. You may select, at your option, one of the
# above-listed licenses.

import tempfile
import unittest
import zipfile
from pathlib import Path

from android.tools import view_binding

HEADER = (
    '<?xml version="1.0" encoding="utf-8"?>\n'
    '<{tag} xmlns:android="http://schemas.android.com/apk/res/android"'
    ' xmlns:tools="http://schemas.android.com/tools"{attrs}>'
)


def layout(tag: str, body: str = "", attrs: str = "") -> str:
    return HEADER.format(tag=tag, attrs=attrs) + body + f"</{tag}>"


class ViewBindingTest(unittest.TestCase):
    def setUp(self) -> None:
        self._tmp = tempfile.TemporaryDirectory()
        self.root = Path(self._tmp.name)

    def tearDown(self) -> None:
        self._tmp.cleanup()

    def _res(self, files: dict[str, str], name: str = "res") -> Path:
        res = self.root / name
        for path, content in files.items():
            (res / path).parent.mkdir(parents=True, exist_ok=True)
            (res / path).write_text(content)
        return res

    def _generate(
        self, files: dict[str, str], deps: dict[str, dict[str, str]] | None = None
    ) -> dict[str, str]:
        dep_res = [(pkg, self._res(f, pkg)) for pkg, f in (deps or {}).items()]
        sources = view_binding.generate("com.example", self._res(files), dep_res)
        return {Path(path).stem: source for path, source in sources.items()}

    def test_fields_and_lookups(self) -> None:
        source = self._generate(
            {
                "layout/activity_main.xml": layout(
                    "LinearLayout",
                    '<TextView android:id="@+id/title_text"/>'
                    '<com.example.Fancy android:id="@+id/fancy"/>'
                    "<Button/>",
                )
            }
        )["ActivityMainBinding"]
        self.assertIn("package com.example.databinding;", source)
        self.assertIn(
            "public final class ActivityMainBinding implements androidx.viewbinding.ViewBinding {",
            source,
        )
        self.assertIn("  private final android.widget.LinearLayout rootView;", source)
        self.assertIn("  public final android.widget.TextView titleText;", source)
        self.assertIn("  public final com.example.Fancy fancy;", source)
        self.assertIn("      id = com.example.R.id.title_text;", source)
        self.assertIn("      if (titleText == null) {", source)
        self.assertIn(
            "inflater.inflate(com.example.R.layout.activity_main, parent, false);",
            source,
        )
        self.assertIn(
            "      return new ActivityMainBinding((android.widget.LinearLayout) rootView, titleText, fancy);",
            source,
        )

    def test_view_types(self) -> None:
        source = self._generate(
            {
                "layout/types.xml": layout(
                    "FrameLayout",
                    '<ViewStub android:id="@+id/stub"/>'
                    '<WebView android:id="@+id/web"/>'
                    '<view class="com.example.Outer$Inner" android:id="@+id/inner"/>'
                    '<View android:id="@+id/space" tools:viewBindingType="Space"/>',
                )
            }
        )["TypesBinding"]
        self.assertIn("public final android.view.ViewStub stub;", source)
        self.assertIn("public final android.webkit.WebView web;", source)
        self.assertIn("public final com.example.Outer.Inner inner;", source)
        self.assertIn("public final android.widget.Space space;", source)

    def test_names(self) -> None:
        source = self._generate(
            {
                "layout/item_row.xml": layout(
                    "FrameLayout",
                    '<TextView android:id="@+id/new"/>'
                    '<TextView android:id="@+id/id"/>'
                    '<TextView android:id="@+id/my.label"/>',
                )
            }
        )["ItemRowBinding"]
        self.assertIn("public final android.widget.TextView new_;", source)
        self.assertIn("      android.widget.TextView id_ = ", source)
        self.assertIn("      id = com.example.R.id.my_label;", source)
        self.assertIn("public final android.widget.TextView myLabel;", source)

    def test_root_with_id_is_the_root_view(self) -> None:
        source = self._generate(
            {"layout/row.xml": layout("TextView", attrs=' android:id="@+id/label"')}
        )["RowBinding"]
        self.assertIn(
            "    android.widget.TextView label = (android.widget.TextView) rootView;",
            source,
        )
        self.assertIn('throw new NullPointerException("rootView");', source)
        self.assertNotIn("missingId", source)

    def test_view_missing_in_a_configuration_is_nullable(self) -> None:
        source = self._generate(
            {
                "layout/main.xml": layout(
                    "FrameLayout",
                    '<TextView android:id="@+id/title"/><Button android:id="@+id/side"/>',
                ),
                "layout-land/main.xml": layout(
                    "LinearLayout", '<EditText android:id="@+id/title"/>'
                ),
            }
        )["MainBinding"]
        self.assertIn("  private final android.view.View rootView;", source)
        self.assertIn("  public final android.view.View title;", source)
        self.assertIn(
            "  @androidx.annotation.Nullable\n  public final android.widget.Button side;",
            source,
        )
        self.assertIn("   *   <li>layout-land/</li>", source)
        self.assertIn(
            "      android.widget.Button side = androidx.viewbinding.ViewBindings"
            ".findChildViewById(rootView, com.example.R.id.side);",
            source,
        )
        self.assertNotIn("if (side == null)", source)

    def test_includes(self) -> None:
        sources = self._generate(
            {
                "layout/screen.xml": layout(
                    "LinearLayout",
                    '<include android:id="@+id/toolbar" layout="@layout/toolbar"/>'
                    '<include android:id="@+id/footer" layout="@layout/footer"/>'
                    '<include android:id="@+id/merged" layout="@layout/merged"/>'
                    '<include android:id="@+id/system" layout="@android:layout/simple_list_item_1"/>',
                ),
                "layout/toolbar.xml": layout("FrameLayout"),
                "layout/merged.xml": layout("merge", '<TextView android:id="@+id/a"/>'),
            },
            deps={"com.dep": {"layout/footer.xml": layout("TextView")}},
        )
        source = sources["ScreenBinding"]
        self.assertIn(
            "  public final com.example.databinding.ToolbarBinding toolbar;", source
        )
        self.assertIn(
            "      com.example.databinding.ToolbarBinding binding_toolbar = "
            "com.example.databinding.ToolbarBinding.bind(toolbar);",
            source,
        )
        self.assertIn(
            "  public final com.dep.databinding.FooterBinding footer;", source
        )
        self.assertIn("  public final android.view.View system;", source)
        self.assertNotIn("merged", source)
        self.assertNotIn("FooterBinding", sources)

    def test_merge_root_inflates_into_parent(self) -> None:
        source = self._generate(
            {"layout/merged.xml": layout("merge", '<TextView android:id="@+id/a"/>')}
        )["MergedBinding"]
        self.assertIn("  private final android.view.View rootView;", source)
        self.assertIn(
            "    inflater.inflate(com.example.R.layout.merged, parent);", source
        )
        self.assertNotIn("attachToParent", source)

    def test_layouts_without_a_binding_class(self) -> None:
        sources = self._generate(
            {
                "layout/ignored.xml": layout(
                    "FrameLayout", attrs=' tools:viewBindingIgnore="true"'
                ),
                "layout/data_bound.xml": layout("layout", "<FrameLayout/>"),
                "values/strings.xml": "<resources/>",
            }
        )
        self.assertEqual(sources, {})

    def test_merge_root_in_some_configurations_fails(self) -> None:
        with self.assertRaisesRegex(ValueError, "merge"):
            self._generate(
                {
                    "layout/mixed.xml": layout("merge"),
                    "layout-land/mixed.xml": layout("FrameLayout"),
                }
            )

    def test_src_zip(self) -> None:
        output = self.root / "out.src.zip"
        view_binding.write_src_zip({"b/B.java": "b", "a/A.java": "a"}, output)
        with zipfile.ZipFile(output) as zip_file:
            self.assertEqual(zip_file.namelist(), ["a/A.java", "b/B.java"])
            self.assertEqual(
                zip_file.getinfo("a/A.java").date_time, (1980, 1, 1, 0, 0, 0)
            )

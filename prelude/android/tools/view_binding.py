# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is dual-licensed under either the MIT license found in the
# LICENSE-MIT file in the root directory of this source tree or the Apache
# License, Version 2.0 found in the LICENSE-APACHE file in the root directory
# of this source tree. You may select, at your option, one of the
# above-listed licenses.

"""
Generates the view binding classes of a resource directory's layouts, as the
Android Gradle plugin does with `buildFeatures { viewBinding = true }`: one
`<package>.databinding.<Layout>Binding` class per layout, with a field for each
view that has an ID. The classes need `androidx.viewbinding:viewbinding` 7.1 or
later on the compile classpath.
"""

import argparse
import os
import re
import xml.etree.ElementTree as ET
import zipfile
from collections.abc import Iterable, Sequence
from dataclasses import dataclass, field
from pathlib import Path

ANDROID_NS = "{http://schemas.android.com/apk/res/android}"
TOOLS_NS = "{http://schemas.android.com/tools}"

NON_NULL = "@androidx.annotation.NonNull"
NULLABLE = "@androidx.annotation.Nullable"
VIEW = "android.view.View"

# Tags that are not views, or whose children are not views of the layout.
_IGNORED_TAGS = {"fragment", "requestFocus", "tag"}

# Views outside `android.widget` that layouts name without a package.
_VIEW_PACKAGES = {
    "SurfaceView": "android.view",
    "TextureView": "android.view",
    "View": "android.view",
    "ViewGroup": "android.view",
    "ViewStub": "android.view",
    "WebView": "android.webkit",
}

# Names of the parameters and locals of the generated methods.
_RESERVED_LOCALS = {"id", "missingId", "rootView"}

_JAVA_KEYWORDS = {
    "abstract", "assert", "boolean", "break", "byte", "case", "catch", "char",
    "class", "const", "continue", "default", "do", "double", "else", "enum",
    "extends", "false", "final", "finally", "float", "for", "goto", "if",
    "implements", "import", "instanceof", "int", "interface", "long", "native",
    "new", "null", "package", "private", "protected", "public", "return",
    "short", "static", "strictfp", "super", "switch", "synchronized", "this",
    "throw", "throws", "transient", "true", "try", "void", "volatile", "while",
}  # fmt: skip


@dataclass(frozen=True)
class View:
    """A view with an ID in one configuration of a layout."""

    id: str
    type: str
    include: str | None = None
    is_root: bool = False


@dataclass
class LayoutConfig:
    """One file of a layout: `layout/main.xml`, `layout-land/main.xml`..."""

    config: str
    root_type: str | None  # None for a <merge> root.
    views: list[View]


@dataclass
class Binding:
    """A field of a binding class: one ID across the configurations of a layout."""

    id: str
    type: str
    include: str | None
    is_root: bool
    present: list[str] = field(default_factory=list)
    absent: list[str] = field(default_factory=list)

    @property
    def name(self) -> str:
        name = camel_case(self.id, capitalize=False)
        return name + "_" if name in _JAVA_KEYWORDS else name

    @property
    def local(self) -> str:
        return self.name + "_" if self.name in _RESERVED_LOCALS else self.name


def camel_case(name: str, capitalize: bool) -> str:
    joined = "".join(
        part[0].upper() + part[1:] for part in re.split("[^a-zA-Z0-9]", name) if part
    )
    return joined if capitalize else joined[:1].lower() + joined[1:]


def binding_class(layout: str) -> str:
    return camel_case(layout, capitalize=True) + "Binding"


def _view_type(element: ET.Element) -> str:
    name = element.get(TOOLS_NS + "viewBindingType")
    if name is None:
        name = element.get("class", VIEW) if element.tag == "view" else element.tag
    if "." in name:
        return name.replace("$", ".")
    return f"{_VIEW_PACKAGES.get(name, 'android.widget')}.{name}"


def _resource_name(value: str | None, resource_type: str) -> str | None:
    match = re.fullmatch(rf"@\+?{resource_type}/([^:]+)", value or "")
    return re.sub("[.-]", "_", match.group(1)) if match else None


def _views(root: ET.Element) -> list[View]:
    views = []
    ignored = {
        child for e in root.iter() if e.tag in _IGNORED_TAGS for child in e.iter()
    }
    for element in root.iter():
        view_id = _resource_name(element.get(ANDROID_NS + "id"), "id")
        if element in ignored or view_id is None or element.tag == "merge":
            continue
        if element.tag == "include":
            if element is root:
                continue
            include = _resource_name(element.get("layout"), "layout")
            views.append(View(view_id, VIEW, include=include))
        else:
            views.append(View(view_id, _view_type(element), is_root=element is root))
    return views


def parse_layout(path: Path, config: str) -> LayoutConfig | None:
    """Returns None for a layout that gets no binding class."""
    root = ET.parse(path).getroot()
    if root.tag == "layout" or root.get(TOOLS_NS + "viewBindingIgnore") == "true":
        return None
    if root.tag == "merge":
        root_type = None
    else:
        root_type = VIEW if root.tag == "include" else _view_type(root)
    return LayoutConfig(config, root_type, _views(root))


def read_layouts(res: Path) -> dict[str, list[LayoutConfig]]:
    """Layouts by name, each with its configurations in a stable order."""
    layouts: dict[str, list[LayoutConfig]] = {}
    configs = sorted(d for d in os.listdir(res) if re.fullmatch("layout(-.*)?", d))
    for config in configs:
        for file in sorted((res / config).glob("*.xml")):
            parsed = parse_layout(file, config)
            if parsed is not None:
                layouts.setdefault(file.stem, []).append(parsed)
    return layouts


def _merge(views: Sequence[View], configs: Sequence[LayoutConfig]) -> Binding:
    """One field for the views of an ID in different configurations."""
    first = views[0]
    same = all(v.type == first.type and v.include == first.include for v in views)
    present = [
        c.config + "/" for c in configs if any(v.id == first.id for v in c.views)
    ]
    absent = [c.config + "/" for c in configs if c.config + "/" not in present]
    return Binding(
        id=first.id,
        type=first.type if same else VIEW,
        include=first.include if same else None,
        is_root=not absent and all(v.is_root for v in views),
        present=present,
        absent=absent,
    )


def bindings_of(configs: Sequence[LayoutConfig]) -> list[Binding]:
    views_by_id: dict[str, list[View]] = {}
    for config in configs:
        for view in config.views:
            views_by_id.setdefault(view.id, []).append(view)
    return [_merge(views, configs) for views in views_by_id.values()]


def root_type_of(layout: str, configs: Sequence[LayoutConfig]) -> str | None:
    root_types = {config.root_type for config in configs}
    if None in root_types and len(root_types) > 1:
        raise ValueError(
            f"layout {layout} has a <merge> root in some configurations only"
        )
    return root_types.pop() if len(root_types) == 1 else VIEW


@dataclass(frozen=True)
class IncludedLayout:
    """A layout that an <include> can name."""

    binding_class: str
    is_merge: bool


def included_layouts(
    package: str, res: Path, deps: Iterable[tuple[str, Path]]
) -> dict[str, IncludedLayout]:
    """The layouts of the resources and of their dependencies, the resources' first."""
    included = {}
    for layout_package, layout_res in [(package, res), *deps]:
        for name, configs in read_layouts(layout_res).items():
            included.setdefault(
                name,
                IncludedLayout(
                    f"{layout_package}.databinding.{binding_class(name)}",
                    all(config.root_type is None for config in configs),
                ),
            )
    return included


def resolve_includes(
    bindings: list[Binding], included: dict[str, IncludedLayout]
) -> list[Binding]:
    """Gives an <include> its layout's binding class, and drops IDs that bind nothing."""
    resolved = []
    for binding in bindings:
        layout = included.get(binding.include or "")
        if binding.include is not None and (layout is None or layout.is_merge):
            # A <merge> layout drops the <include>'s ID; the other layouts get no class.
            if layout is not None:
                continue
            binding.include = None
        elif layout is not None:
            binding.include = layout.binding_class
        resolved.append(binding)
    return resolved


def _javadoc(binding: Binding) -> list[str]:
    if not binding.absent:
        return []
    lines = [
        "  /**",
        "   * This binding is not available in all configurations.",
        "   * <p>",
    ]
    for title, configs in [("Present", binding.present), ("Absent", binding.absent)]:
        lines += [f"   * {title}:", "   * <ul>"]
        lines += [f"   *   <li>{config}</li>" for config in configs]
        lines += ["   * </ul>", "   *"]
    return lines[:-1] + ["   */"]


def _field_type(binding: Binding) -> str:
    return binding.include or binding.type


def _annotation(binding: Binding) -> str:
    return NULLABLE if binding.absent else NON_NULL


def render_fields(root_type: str, bindings: Sequence[Binding]) -> list[str]:
    lines = [f"  {NON_NULL}", f"  private final {root_type} rootView;", ""]
    for binding in bindings:
        lines += _javadoc(binding)
        lines += [f"  {_annotation(binding)}"]
        lines += [f"  public final {_field_type(binding)} {binding.name};", ""]
    return lines


def render_constructor(
    cls: str, root_type: str, bindings: Sequence[Binding]
) -> list[str]:
    params = [f"{NON_NULL} {root_type} rootView"]
    params += [f"{_annotation(b)} {_field_type(b)} {b.name}" for b in bindings]
    lines = [f"  private {cls}(" + ",\n      ".join(params) + ") {"]
    lines += ["    this.rootView = rootView;"]
    lines += [f"    this.{b.name} = {b.name};" for b in bindings]
    return lines + ["  }", ""]


def render_inflate(cls: str, layout: str, merge: bool) -> list[str]:
    inflater = f"{NON_NULL} android.view.LayoutInflater inflater"
    if merge:
        return [
            f"  {NON_NULL}",
            f"  public static {cls} inflate({inflater},",
            f"      {NON_NULL} android.view.ViewGroup parent) {{",
            "    if (parent == null) {",
            '      throw new NullPointerException("parent");',
            "    }",
            f"    inflater.inflate({layout}, parent);",
            "    return bind(parent);",
            "  }",
            "",
        ]
    return [
        f"  {NON_NULL}",
        f"  public static {cls} inflate({inflater}) {{",
        "    return inflate(inflater, null, false);",
        "  }",
        "",
        f"  {NON_NULL}",
        f"  public static {cls} inflate({inflater},",
        f"      {NULLABLE} android.view.ViewGroup parent, boolean attachToParent) {{",
        f"    {VIEW} root = inflater.inflate({layout}, parent, false);",
        "    if (attachToParent) {",
        "      parent.addView(root);",
        "    }",
        "    return bind(root);",
        "  }",
        "",
    ]


def _lookup(binding: Binding, r_id: str) -> list[str]:
    """Finds a binding's view in `rootView`, leaving the missing ID in `id`."""
    view_type = VIEW if binding.include else binding.type
    find = "androidx.viewbinding.ViewBindings.findChildViewById(rootView, {})"
    if binding.is_root:
        return [f"      {view_type} {binding.local} = ({view_type}) rootView;"]
    if binding.absent:
        return [f"      {view_type} {binding.local} = {find.format(r_id)};"]
    return [
        f"      id = {r_id};",
        f"      {view_type} {binding.local} = {find.format('id')};",
        f"      if ({binding.local} == null) {{",
        "        break missingId;",
        "      }",
    ]


def _bind_statements(r_class: str, bindings: Sequence[Binding]) -> list[str]:
    lines = []
    for binding in bindings:
        lines += _lookup(binding, f"{r_class}.id.{binding.id}")
        if binding.include:
            include = f"{binding.include}.bind({binding.local})"
            if binding.absent:
                include = f"{binding.local} != null ? {include} : null"
            lines += [f"      {binding.include} binding_{binding.local} = {include};"]
        lines += [""]
    return lines


def render_bind(
    cls: str, r_class: str, root_type: str, bindings: Sequence[Binding]
) -> list[str]:
    root = "rootView" if root_type == VIEW else f"({root_type}) rootView"
    args = [root] + [f"binding_{b.local}" if b.include else b.local for b in bindings]
    body = _bind_statements(r_class, bindings)
    body += [f"      return new {cls}(" + ", ".join(args) + ");"]
    lines = [
        f"  {NON_NULL}",
        f"  public static {cls} bind({NON_NULL} {VIEW} rootView) {{",
    ]
    if not any(not b.absent and not b.is_root for b in bindings):
        lines += [
            "    if (rootView == null) {",
            '      throw new NullPointerException("rootView");',
            "    }",
        ]
        return lines + [line[2:] for line in body] + ["  }"]
    lines += ["    int id;", "    missingId: {"] + body + ["    }"]
    return lines + [
        "    String missingId = rootView.getResources().getResourceName(id);",
        '    throw new NullPointerException("Missing required view with ID: ".concat(missingId));',
        "  }",
    ]


def render(
    package: str, layout: str, root_type: str | None, bindings: Sequence[Binding]
) -> str:
    cls = binding_class(layout)
    r_class = f"{package}.R"
    merge = root_type is None
    root_type = root_type or VIEW
    lines = [
        "// Generated by view binder compiler. Do not edit!",
        f"package {package}.databinding;",
        "",
        f"public final class {cls} implements androidx.viewbinding.ViewBinding {{",
    ]
    lines += render_fields(root_type, bindings)
    lines += render_constructor(cls, root_type, bindings)
    lines += [
        "  @Override",
        f"  {NON_NULL}",
        f"  public {root_type} getRoot() {{",
        "    return rootView;",
        "  }",
        "",
    ]
    lines += render_inflate(cls, f"{r_class}.layout.{layout}", merge)
    lines += render_bind(cls, r_class, root_type, bindings)
    return "\n".join(lines + ["}", ""])


def generate(
    package: str, res: Path, deps: Sequence[tuple[str, Path]]
) -> dict[str, str]:
    """The binding classes' sources, by path."""
    included = included_layouts(package, res, deps)
    sources = {}
    for layout, configs in read_layouts(res).items():
        bindings = resolve_includes(bindings_of(configs), included)
        path = f"{package.replace('.', '/')}/databinding/{binding_class(layout)}.java"
        sources[path] = render(package, layout, root_type_of(layout, configs), bindings)
    return sources


def write_src_zip(sources: dict[str, str], output: Path) -> None:
    with zipfile.ZipFile(output, "w", zipfile.ZIP_DEFLATED) as zip_file:
        for path in sorted(sources):
            zip_file.writestr(
                zipfile.ZipInfo(path, (1980, 1, 1, 0, 0, 0)), sources[path]
            )


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--res", type=Path, required=True, help="resource directory")
    parser.add_argument(
        "--package-file",
        type=Path,
        required=True,
        help="file holding the R class's package",
    )
    parser.add_argument(
        "--dep",
        nargs=2,
        action="append",
        default=[],
        metavar=("PACKAGE_FILE", "RES"),
        help="resources of a dependency, whose layouts an <include> can name",
    )
    parser.add_argument(
        "--output", type=Path, required=True, help="the .src.zip to write"
    )
    args = parser.parse_args()
    deps = [
        (Path(package_file).read_text().strip(), Path(res))
        for package_file, res in args.dep
    ]
    sources = generate(args.package_file.read_text().strip(), args.res, deps)
    write_src_zip(sources, args.output)


if __name__ == "__main__":
    main()

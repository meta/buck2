# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is dual-licensed under either the MIT license found in the
# LICENSE-MIT file in the root directory of this source tree or the Apache
# License, Version 2.0 found in the LICENSE-APACHE file in the root directory
# of this source tree. You may select, at your option, one of the
# above-listed licenses.

def _filter_empty_strings(string_list):
    return filter(lambda d: d != "", string_list)

def _parse_prefix_mappings(raw_rules):
    rules = []
    for raw_rule in raw_rules:
        (match, replace) = raw_rule.split("->", 1)

        (cell, root_dir) = match.split("//")
        match = struct(cell = cell, root_dir = root_dir)

        (cell, root_dir) = replace.split("//")
        replace = struct(cell = cell, root_dir = root_dir)

        rules.append(struct(match = match, replace = replace))

    return rules

def _read_oss_list(key):
    return _filter_empty_strings(read_config("oss", key, "").split(" "))

# Hardcoded rewrite rules that apply to many projects and only produce targets
# within the shim cell. They are applied after the rules from .buckconfig, and
# will not be applied if any other rules match.
IMPLICIT_REWRITE_RULES = {
    "fbcode": struct(
        exact = {
            "common/rust/shed/fbinit:fbinit": "third-party/rust:fbinit",
            "common/rust/shed/sorted_vector_map:sorted_vector_map": "third-party/rust:sorted_vector_map",
            "watchman/rust/watchman_client:watchman_client": "third-party/rust:watchman_client",
        },
        dirs = [
            ("third-party-buck/platform010/build/supercaml", "third-party/ocaml"),
            ("third-party-buck/platform010/build", "third-party"),
        ],
    ),
    "fbsource": struct(
        dirs = [
            ("third-party", "third-party"),
        ],
    ),
    "third-party": struct(
        dirs = [
            ("", "third-party"),
        ],
    ),
}

def _default_rewrite_ctx():
    """
    The rewrites for the BUCK file that is being evaluated: the cell it is in,
    and the settings in the buckconfig of that cell.

    Only a function that runs for a BUCK file sees those. The top level of a
    `.bzl` file runs once, for the cell that the `.bzl` file is in, whichever
    cells load it.
    """

    # Cell the BUCK file being processed belongs to
    active_cell = native.get_cell_name()

    # The root cell of this project, extracted from the "root" alias.
    # Targets that explicitly reference this cell will not be rewritten, and
    # targets that do not end up referencing a cell will be replaced with
    # targets that reference this cell
    root_cell = read_config("cell_aliases", "root", "root")

    # The cell this file and the rest of the shim directory belong to,
    # generally "shim" and does not need to be set.
    shim_cell = read_config("oss", "shim_cell", "shim")

    # The internal cell this project originally belonged to.
    #
    # When applying rewrites, the cell of the target is often considered.
    # Targets that do not explicitly specify a cell (eg: "//foo:bar") will be
    # considered to belong to the internal cell.
    internal_cell = read_config("oss", "internal_cell", "fbcode")

    # There can be situations where a target specifies a cell explicitly and
    # the path is part of the local checkout, rather than potentially needing
    # to be shimmed. In this case, we want to rewrite the target to use the
    # root cell.
    #
    # If a target's cell is unspecified or matches the internal cell, and the
    # path starts with an entry in this list, the cell is replaced with the
    # root cell.
    #
    # Entries are separated by spaces, and evaluated in order. Once a match is
    # found, the rewrite is complete and the following entries will not be
    # evaluated.
    #
    # Examples:
    #     internal_cell//oss_project/foo:bar -> root//oss_project/foo:bar
    project_dirs = _read_oss_list("project_dirs")

    # There are some situations where prefix of the internal directory
    # structure is removed from the public filepaths, such as rewriting
    # "internal/foo/bar/baz" to "oss/baz". When this happens, the BUCK files
    # are not converted to reflect the public directory structure, and targets
    # need to be rewritten to account for the discrepancy.
    #
    # Entries behave similarly to `project_dirs`, except that the root
    # directory will also be removed from the path in the rewritten target.
    # This setting is applied after `project_dirs`.
    #
    # Entries are separated by spaces and evaluated in order. Once a match is
    # found, the rewrite is complete and the following entries will not be
    # evaluated.
    #
    # Examples:
    #     //oss_project/foo:bar -> root//foo:bar
    #     internal_cell//oss_project/foo:bar -> root//foo:bar
    stripped_root_dirs = _read_oss_list("stripped_root_dirs")

    # Internally, most code shares the same cell in a monorepo, but public
    # projects only contain a subset, importing dependencies via git
    # submodules or other mechanisms. When this happens, the dependency may
    # end up in a different filepath, or may have it's own buck2 configuration
    # and should be treated as an on disk external cell.
    #
    # If the target's cell matches (or, if unspecified, the internal cell
    # matches), and the target's path is within the root directory, both the
    # cell and root directory prefix are replaced with the new values.
    #
    # Entries are in the form of "MATCH->REPLACEMENT". Both MATCH and
    # replacement shall be in the format of "CELL//DIR_PREFIX".
    #
    # Entries are separated by spaces and evaluated in order. Once a match is
    # found, the rewrite is complete and the following entries will not be
    # evaluated.
    #
    # Examples:
    #     internal//foo->foo//foo; internal//foo/bar:baz -> foo//foo/bar:baz
    prefix_mappings = _parse_prefix_mappings(_read_oss_list("prefix_mappings"))

    return struct(
        cells = struct(
            active = active_cell,
            root = root_cell,
            shim = shim_cell,
            internal = internal_cell,
        ),
        project_dirs = project_dirs,
        stripped_root_dirs = stripped_root_dirs,
        prefix_mappings = prefix_mappings,
        implicit_rewrite_rules = IMPLICIT_REWRITE_RULES,
    )

"""
Rewrite an internal target string to one that is compatible with this OSS
project.

Some example use cases for this:
- Map dependency targets to shim targets in this dir
- Handle mismatching buck roots between internal and oss
  (eg: internal/oss-project/... is exposed externally as oss-project/...)
- Handle submodules that result in filepaths that do not match internal
  (eg: internal/my_library/... and oss-project/my_library/my_library/...)
"""

def translate_target(target: str, ctx = None) -> str:
    if "//" not in target:
        # This is a local target, aka ":foo". Don't touch
        return target

    if ctx == None:
        ctx = _default_rewrite_ctx()

    (cell, path) = target.split("//", 1)
    # Ignore the optional @ when matching cells; preserve unmatched targets verbatim.
    cell = cell.removeprefix("@")

    if cell == ctx.cells.root:
        # This cell is explicitly root. Don't touch
        return target

    resolved_cell = ctx.cells.active if cell == "" else cell
    internal_cell = ctx.cells.internal if resolved_cell == ctx.cells.root else resolved_cell

    if internal_cell == ctx.cells.internal:
        for d in ctx.project_dirs:
            if _path_rooted_in_dir(path, d):
                return ctx.cells.root + "//" + path

        for d in ctx.stripped_root_dirs:
            if _path_rooted_in_dir(path, d):
                return ctx.cells.root + "//" + _strip_root_dir_from_path(path, d)

    for rule in ctx.prefix_mappings:
        if internal_cell == rule.match.cell and _path_rooted_in_dir(path, rule.match.root_dir):
            return rule.replace.cell + "//" + _swap_root_dir_for_path(path, rule.match.root_dir, rule.replace.root_dir)

    rules = ctx.implicit_rewrite_rules.get(internal_cell)

    if rules == None:
        # No implicit rewrite rules
        return target

    exact = getattr(rules, "exact", {}).get(path)
    if exact != None:
        return ctx.cells.shim + "//" + exact

    for match_root_dir, replace_root_dir in getattr(rules, "dirs", []):
        if _path_rooted_in_dir(path, match_root_dir):
            return ctx.cells.shim + "//" + _swap_root_dir_for_path(path, match_root_dir, replace_root_dir)

    return target

def _path_rooted_in_dir(path: str, d: str) -> bool:
    return d == "" or path == d or path.startswith(d + "/") or path.startswith(d + ":")

def _strip_root_dir_from_path(path: str, d: str) -> str:
    return path.removeprefix(d).removeprefix("/")

def _swap_root_dir_for_path(path: str, root_dir: str, new_root_dir) -> str:
    suffix = _strip_root_dir_from_path(path, root_dir)
    if not suffix.startswith(":"):
        suffix = "/" + suffix
    replace_path = new_root_dir.removesuffix("/") + suffix
    return replace_path.removeprefix("/")

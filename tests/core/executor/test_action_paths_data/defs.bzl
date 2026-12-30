# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is dual-licensed under either the MIT license found in the
# LICENSE-MIT file in the root directory of this source tree or the Apache
# License, Version 2.0 found in the LICENSE-APACHE file in the root directory
# of this source tree. You may select, at your option, one of the
# above-listed licenses.

_COPY = """
        test "${BUCK_SCRATCH_PATH+x}" = ""
        test "$1" = inputs/first
        test "$SECOND" = inputs/second
        test "$2" = outputs/result.txt
        test ! -e BUCK
        cat "$1" "$SECOND" > "$2"
    """

_PARALLEL_COPY = (
    """
        set -C
        case "$3" in
            /*) ;;
            *) echo "Parallel copy requires an absolute rendezvous directory" >&2; exit 1 ;;
        esac
        : > "$3/$4.ready"
        remaining=100
        while [ ! -f "$3/$5.ready" ]; do
            if [ "$remaining" -eq 0 ]; then
                echo "Parallel copy $4 timed out waiting for $5" >&2
                exit 1
            fi
            remaining=$((remaining - 1))
            sleep 0.1
        done
    """
    + _COPY
)

def _copy(ctx):
    out = ctx.actions.declare_output("result.txt", has_content_based_path = False)
    output = out.as_output()
    case = ctx.attrs.case
    script = _COPY
    first_path = "inputs/first"
    second_path = "inputs/second"
    output_path = "outputs/result.txt"
    if case == "absolute":
        first_path = "/inputs/first"
    elif case == "escape":
        first_path = "../first"
    elif case == "duplicate":
        second_path = first_path
    elif case == "ancestor":
        output_path = "inputs/first/child"
    elif case == "wrong_mapping":
        first_path = "inputs/wrong"
    elif case == "missing_output":
        script = 'cat "$1" "$SECOND" > "$2.not-declared"'
    elif case == "parallel":
        script = _PARALLEL_COPY

    second = ctx.attrs.second
    if case in ("path_only", "path_and_contents"):
        second = ctx.actions.declare_output("generated.txt", has_content_based_path = True)
        ctx.actions.write(second, "second\n")

    paths = [(ctx.attrs.first, first_path), (output, output_path)]
    if case != "unmapped":
        paths.append((second, second_path))
    if case == "duplicate_artifact":
        paths.append((ctx.attrs.first, "inputs/another"))
    env = {"SECOND": cmd_args(second)}
    if case == "injected_scratch":
        env["BUCK_SCRATCH_PATH"] = "scratch"
    args = ["/bin/sh", "-ec", script, "copy", ctx.attrs.first, output]
    if case == "parallel":
        role = ctx.attrs.parallel_role
        peer = {"a": "b", "b": "a"}[role]
        args += [ctx.attrs.parallel_rendezvous, role, peer]
    if case in ("path_only", "path_and_contents"):
        env["SECOND"] = cmd_args(second, ignore_artifacts = True)
        if case == "path_and_contents":
            args = cmd_args(args, hidden = second)

    ctx.actions.run(
        args,
        category = "copy_inputs",
        env = env,
        artifact_paths = paths,
        working_directory = "work",
        local_only = case == "parallel",
        scratch = False,
    )
    return [DefaultInfo(default_output = out)]

def _normal(ctx):
    out = ctx.actions.declare_output("result.txt", has_content_based_path = False)
    ctx.actions.run(
        ["/bin/sh", "-ec", 'test -d "$BUCK_SCRATCH_PATH"; cat "$2" "$3" > "$1"', "copy", out.as_output(), ctx.attrs.first, ctx.attrs.second],
        category = "copy_inputs",
        **({"scratch": False} if ctx.attrs.disable_scratch else {}),
    )
    return [DefaultInfo(default_output = out)]

copy = rule(
    impl = _copy,
    attrs = {
        "case": attrs.string(default = ""),
        "first": attrs.source(),
        "parallel_rendezvous": attrs.string(default = ""),
        "parallel_role": attrs.string(default = ""),
        "second": attrs.source(),
    },
)
normal = rule(
    impl = _normal,
    attrs = {
        "disable_scratch": attrs.bool(default = read_config("fixture", "disable_scratch", "false") == "true"),
        "first": attrs.source(),
        "second": attrs.source(),
    },
)

def _check_mapped_root(ctx):
    out = ctx.actions.declare_output("result.txt", has_content_based_path = False)
    output = out.as_output()
    script = """
        if test -e TARGETS.fixture; then
            echo 'fixture build file is visible' >&2
            exit 17
        fi
        printf 'private root\\n' > "$1"
    """
    ctx.actions.run(
        ["/bin/sh", "-ec", script, "check_root", output],
        category = "check_mapped_root",
        **({"artifact_paths": [(output, "result.txt")]} if ctx.attrs.mapped else {}),
    )
    return [DefaultInfo(default_output = out)]

check_mapped_root = rule(
    impl = _check_mapped_root,
    attrs = {"mapped": attrs.bool()},
)

def _argv0(ctx):
    shell = ctx.actions.declare_output("shell", has_content_based_path = False)
    ctx.actions.run(["/bin/cp", "-p", "/bin/bash", shell.as_output()], category = "copy_shell", local_only = True)
    out = ctx.actions.declare_output("argv0.txt", has_content_based_path = False)
    ctx.actions.run(
        [
            cmd_args(shell, format = "./{}"),
            "-c",
            'printf "%s\\n" "$0" > "$OUT"',
        ],
        env = {"OUT": cmd_args(out.as_output())},
        artifact_paths = [(shell, "bin/shell"), (out.as_output(), "argv0.txt")],
        category = "capture_argv0",
        local_only = True,
    )
    return [DefaultInfo(default_output = out)]

argv0 = rule(impl = _argv0, attrs = {})

InputSet = transitive_set(args_projections = {"command": lambda value: value})

def _copy_tset(ctx):
    inner = ctx.actions.tset(
        InputSet,
        value = cmd_args(hidden = ctx.attrs.second, experimental_salt_hidden = ctx.attrs.salted),
    )
    transitive = ctx.actions.tset(InputSet, children = [inner]).project_as_args("command")
    out = ctx.actions.declare_output("result.txt")
    ctx.actions.run(
        cmd_args(
            ["/bin/sh", "-ec", 'cat "$1" inputs/second > "$2"', "copy", ctx.attrs.first, out.as_output()],
            hidden = transitive,
        ),
        artifact_paths = [(ctx.attrs.first, "inputs/first"), (ctx.attrs.second, "inputs/second"), (out.as_output(), "result.txt")],
        category = "copy_tset",
        working_directory = "work",
    )
    return [DefaultInfo(default_output = out)]

copy_tset = rule(
    impl = _copy_tset,
    attrs = {
        "first": attrs.source(),
        "salted": attrs.bool(),
        "second": attrs.source(),
    },
)

def _pair(ctx):
    file = ctx.actions.declare_output("a.txt", has_content_based_path = False)
    directory = ctx.actions.declare_output("z-dir", dir = True, has_content_based_path = False)
    script = 'cat "$1" > "$2"; mkdir "$3"; cat "$4" > "$3/data.txt"'
    mapped_directory = "outputs/a"
    if ctx.attrs.missing_directory:
        mapped_directory = "outputs/unwritten"
        script = 'cat "$1" > "$2"; mkdir outputs/a; cat "$4" > outputs/a/data.txt'
    ctx.actions.run(
        [
            "/bin/sh",
            "-ec",
            script,
            "pair",
            ctx.attrs.first,
            file.as_output(),
            directory.as_output(),
            ctx.attrs.second,
        ],
        artifact_paths = [
            (ctx.attrs.first, "inputs/first"),
            (ctx.attrs.second, "inputs/second"),
            (file.as_output(), "outputs/z"),
            (directory.as_output(), mapped_directory),
        ],
        category = "pair",
        working_directory = "work",
    )
    return [DefaultInfo(default_output = file, sub_targets = {"dir": [DefaultInfo(default_output = directory)]})]

pair = rule(
    impl = _pair,
    attrs = {
        "first": attrs.source(),
        "missing_directory": attrs.bool(default = False),
        "second": attrs.source(),
    },
)

def _projected(ctx):
    directory = ctx.actions.copied_dir("bundle", {"nested/data.txt": ctx.attrs.first})
    data = directory.project("nested/data.txt")
    out = ctx.actions.declare_output("result.txt")
    ctx.actions.run(
        cmd_args(
            ["/bin/sh", "-ec", 'test "$1" = ./info.txt; cat "inputs/$1" > "$2"', "copy", cmd_args(data, relative_to = (ctx.attrs.anchor, 1)), out.as_output()],
            hidden = ctx.attrs.anchor,
        ),
        artifact_paths = [(data, "inputs/info.txt"), (ctx.attrs.anchor, "inputs/anchor"), (out.as_output(), "result.txt")],
        category = "copy_projected",
        working_directory = "work",
    )
    return [DefaultInfo(default_output = out)]

projected = rule(impl = _projected, attrs = {"anchor": attrs.source(), "first": attrs.source()})

PathSet = transitive_set(json_projections = {"paths": lambda value: value})

ProjectionInfo = provider(fields = ["paths"])

def _projection_warm_root(ctx):
    node = ctx.actions.tset(PathSet, value = [(ctx.attrs.first, "inputs/first")])
    return [DefaultInfo(), ProjectionInfo(paths = node.project_as_json("paths"))]

projection_warm_root = rule(impl = _projection_warm_root, attrs = {"first": attrs.source()})

def _copy_projection(ctx):
    first = ctx.attrs.first
    second = ctx.attrs.second
    out = ctx.actions.declare_output("result.txt", has_content_based_path = False)
    output = out.as_output()
    script = 'test "$1" = inputs/first; test "$2" = outputs/result.txt; test "${BUCK_SCRATCH_PATH+x}" = ""; cat "$1" inputs/second > "$2"'
    rows = [(first, "inputs/first"), (second, "inputs/second")]
    if ctx.attrs.overlap:
        third = ctx.actions.write("third.txt", "third\n", has_content_based_path = False)
        rows.append((third, "inputs/third"))
        script = 'test "$(cat inputs/third)" = third; ' + script
        if ctx.attrs.third_alias != None:
            rows[2] = (third, ctx.attrs.third_alias)
            script = """
                set -- "$1" "$2" inputs/alias-*
                test "$#" -eq 3
                { printf "%s\\n" "$3"; cat "$1" inputs/second "$3"; } > "$2"
            """
    args = [
        "/bin/sh",
        "-ec",
        script,
        "copy",
        cmd_args(first, ignore_artifacts = True),
        output,
    ]
    paths = [(output, "outputs/result.txt")]
    projections = {}
    if ctx.attrs.shared:
        if ctx.attrs.overlap == "diamond":
            leaf = ctx.actions.tset(PathSet, value = [rows[0]])
            left = ctx.actions.tset(PathSet, value = [rows[1]], children = [leaf])
            right = ctx.actions.tset(PathSet, value = [rows[2]], children = [leaf])
            roots = [ctx.actions.tset(PathSet, children = [left, right])]
        elif ctx.attrs.overlap == "independent_roots":
            roots = [
                ctx.actions.tset(PathSet, value = rows[:2]),
                ctx.actions.tset(PathSet, value = [rows[0], rows[2]]),
            ]
        else:
            roots = [ctx.actions.tset(PathSet, value = rows)]
        if ctx.attrs.overlap == "explicit":
            paths.append((first, "inputs/first"))
        projections["artifact_path_projections"] = [root.project_as_json("paths") for root in roots]
    else:
        args = cmd_args(args, hidden = [artifact for artifact, _ in rows])
        paths += rows
    ctx.actions.run(args, artifact_paths = paths, category = "copy_projection", working_directory = "work", **projections)
    return [DefaultInfo(default_output = out)]

copy_projection = rule(
    impl = _copy_projection,
    attrs = {
        "first": attrs.source(),
        "overlap": attrs.string(default = ""),
        "second": attrs.source(),
        "shared": attrs.bool(),
        "third_alias": attrs.option(attrs.string(), default = None),
    },
)

def _projection_directory(ctx):
    tree = ctx.actions.copied_dir(
        "directory-source",
        {"nested/data.txt": ctx.attrs.data},
        has_content_based_path = False,
    )
    out = ctx.actions.declare_output("result.txt", has_content_based_path = False)
    output = out.as_output()
    args = ["/bin/sh", "-ec", 'cat inputs/tree/nested/data.txt > "$1"', "copy", output]
    paths = [(output, "outputs/result.txt")]
    projections = {}
    if ctx.attrs.shared:
        node = ctx.actions.tset(PathSet, value = [(tree, "inputs/tree")])
        projections["artifact_path_projections"] = [node.project_as_json("paths")]
    else:
        args = cmd_args(args, hidden = tree)
        paths.append((tree, "inputs/tree"))
    ctx.actions.run(args, artifact_paths = paths, category = "projection_directory", working_directory = "work", **projections)
    return [DefaultInfo(default_output = out)]

projection_directory = rule(impl = _projection_directory, attrs = {"data": attrs.source(), "shared": attrs.bool()})

def _internal_symlink_tree(ctx, first):
    tree = ctx.actions.declare_output("internal-tree", dir = True, has_content_based_path = False)
    ctx.actions.run(
        [
            "/bin/sh",
            "-ec",
            'mkdir -p "$2/nested"; cp "$1" "$2/data.txt"; ln -s ../data.txt "$2/nested/link"',
            "make-tree",
            first,
            tree.as_output(),
        ],
        category = "make_internal_symlink_tree",
    )
    return tree

def _projection_validation(ctx):
    case = ctx.attrs.case
    first = ctx.attrs.first
    second = ctx.attrs.second
    rows = [(first, "inputs/first")]
    if case == "absolute":
        rows = [(first, "/inputs/first")]
    elif case == "parent":
        rows = [(first, "../first")]
    elif case == "empty_path":
        rows = [(first, "")]
    elif case == "malformed_node":
        rows = "not a row sequence"
    elif case == "malformed_row":
        rows = [(first,)]
    elif case == "malformed_artifact":
        rows = [("not an artifact", "inputs/first")]
    elif case == "malformed_path":
        rows = [(first, 17)]
    elif case == "equal_bytes":
        duplicate = ctx.actions.write("distinct-first.txt", "first\n", has_content_based_path = False)
        rows.append((duplicate, "inputs/first"))
    elif case == "ancestor":
        rows.append((second, "inputs/first/child"))
    elif case in ("directory_first", "directory_last"):
        tree = ctx.actions.copied_dir("ancestor-tree", {"existing": first}, has_content_based_path = False)
        rows = [(tree, "inputs/tree"), (second, "inputs/tree/new-child")]
        if case == "directory_last":
            rows = [rows[1], rows[0]]
    elif case == "internal_symlink":
        rows = [(_internal_symlink_tree(ctx, first), "inputs/tree")]
    elif case in ("escaping_symlink", "unmapped_input_with_escaping_symlink"):
        tree = ctx.actions.symlinked_dir("escape-tree", {"link": first}, has_content_based_path = False)
        rows = [(tree, "inputs/tree")]

    if case == "no_outputs":
        node = ctx.actions.tset(PathSet, value = rows)
        ctx.actions.run(
            ["/bin/true"],
            artifact_path_projections = [node.project_as_json("paths")],
            category = "projection_validation",
            working_directory = "work",
        )
        return [DefaultInfo()]

    out = ctx.actions.declare_output("result.txt", has_content_based_path = False)
    output = out.as_output()
    args = ["/bin/sh", "-ec", 'printf "ran\\n" > "$1"', "check", output]
    paths = [(output, "inputs/first" if case == "output_collision" else "result.txt")]
    if case == "projected_output":
        rows.append((output, "result.txt"))
    elif case in ("warm_valid", "warm_conflict"):
        args = ["/bin/sh", "-ec", 'cat inputs/first > "$1"', "check", output]
    elif case == "internal_symlink":
        args = ["/bin/sh", "-ec", 'test -L inputs/tree/nested/link; cat inputs/tree/nested/link > "$1"', "check", output]
    elif case == "digest_only":
        args = cmd_args(args, hidden = cmd_args(hidden = second, experimental_salt_hidden = True))
    elif case in ("path_only", "path_and_contents"):
        generated = ctx.actions.write("generated.txt", "first\n", has_content_based_path = True)
        args = [
            "/bin/sh",
            "-ec",
            'test "$1" = inputs/generated; cat "$1" > "$2"',
            "check",
            cmd_args(generated, ignore_artifacts = True),
            output,
        ]
        if case == "path_and_contents":
            rows.append((generated, "inputs/generated"))
    elif case in ("unmapped_input", "unmapped_input_with_escaping_symlink"):
        args.append(second)
    elif case in ("explicit_duplicate", "explicit_duplicate_with_projection"):
        paths += [(first, "inputs/first"), (first, "inputs/first")]

    if case in ("warm_valid", "warm_conflict"):
        projections = [ctx.attrs.warm_root[ProjectionInfo].paths]
        if case == "warm_conflict":
            duplicate = ctx.actions.write("distinct-first.txt", "first\n", has_content_based_path = False)
            node = ctx.actions.tset(PathSet, value = [(duplicate, "inputs/first")])
            projections.append(node.project_as_json("paths"))
    elif case in ("directory_first", "directory_last"):
        projections = [ctx.actions.tset(PathSet, value = [row]).project_as_json("paths") for row in rows]
    else:
        node = ctx.actions.tset(PathSet, value = rows)
        projections = [node.project_as_json("paths")]
        if case == "two_paths":
            other = ctx.actions.tset(PathSet, value = [(first, "inputs/other")])
            projections.append(other.project_as_json("paths"))
    kwargs = {"artifact_path_projections": tuple(projections)}
    if case == "explicit_duplicate":
        kwargs = {}
        args = cmd_args(args, hidden = first)
    if case != "unmapped_output":
        kwargs["artifact_paths"] = paths
    ctx.actions.run(args, category = "projection_validation", working_directory = "work", **kwargs)
    return [DefaultInfo(default_output = out)]

projection_validation = rule(
    impl = _projection_validation,
    attrs = {
        "case": attrs.string(),
        "first": attrs.source(),
        "second": attrs.source(),
        "warm_root": attrs.option(attrs.dep(providers = [ProjectionInfo]), default = None),
    },
)

def _projection_replay(ctx):
    extra = ctx.actions.write("extra.txt", "associated\n")
    associated = ctx.attrs.src.with_associated_artifacts([extra])
    root = ctx.actions.tset(PathSet, value = [(associated, "inputs/source")])
    out = ctx.actions.declare_output("result.txt")
    ctx.actions.run(
        ["/bin/sh", "-ec", 'cat inputs/source inputs/extra > "$1"', "copy", out.as_output()],
        artifact_path_projections = [root.project_as_json("paths")],
        artifact_paths = [(extra, "inputs/extra"), (out.as_output(), "result.txt")],
        category = "projection_replay",
        scratch = False,
    )
    return [DefaultInfo(default_output = out)]

projection_replay = rule(impl = _projection_replay, attrs = {"src": attrs.source()})

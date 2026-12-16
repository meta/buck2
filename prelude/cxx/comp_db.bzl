# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is dual-licensed under either the MIT license found in the
# LICENSE-MIT file in the root directory of this source tree or the Apache
# License, Version 2.0 found in the LICENSE-APACHE file in the root directory
# of this source tree. You may select, at your option, one of the
# above-listed licenses.

load("@prelude//:paths.bzl", "paths")
load("@prelude//cxx:cxx_toolchain_types.bzl", "CxxInternalTools", "CxxPlatformInfo", "CxxToolchainInfo")
load("@prelude//utils:argfile.bzl", "at_argfile")
load("@prelude//utils:buckconfig.bzl", "read_string")
load("@prelude//utils:lazy.bzl", "lazy")
load(
    ":compile_types.bzl",
    "CxxSrcCompileCommand",  # @unused Used as a type
    "CxxSrcPrecompileCommand",  # @unused Used as a type
)
load(":cxx_context.bzl", "get_cxx_toolchain_info")
load(":cxx_library_utility.bzl", "EMPTY_DEFAULT_INFO")

_BATCH_COMPILATION_DATABASE = read_string("cxx", "batch_compilation_database", "false", root_cell = True) == "true"

# Provider that exposes the compilation database information
CxxCompilationDbInfo = provider(
    fields = {
        "info": provider_field(typing.Any, default = None),  # A map of the file (an `Artifact`) to its corresponding `CxxSrcCompileCommand`
        "platform": provider_field(typing.Any, default = None),  # platform for this compilation database
        "precompile_info": provider_field(typing.Any, default = {}),  # A map of the file (an `Artifact`) to its corresponding `CxxSrcPrecompileCommand`
        "toolchain": provider_field(typing.Any, default = None),  # toolchain for this compilation database
    }
)

def make_compilation_db_info(
    src_compile_cmds: list[CxxSrcCompileCommand],
    precompile_cmds: list[CxxSrcPrecompileCommand],
    toolchain_info: CxxToolchainInfo,
    platform_info: CxxPlatformInfo,
) -> CxxCompilationDbInfo:
    return CxxCompilationDbInfo(
        info = {compile_cmd.src: compile_cmd for compile_cmd in src_compile_cmds},
        precompile_info = {compile_cmd.src: compile_cmd for compile_cmd in precompile_cmds},
        platform = platform_info,
        toolchain = toolchain_info,
    )

# Start each block in the `make_comp_db.py gen-batch` batch file; no compiler argument is either string.
_GEN_BATCH_CMD_SEPARATOR = "--mk-comp-db-cmd"
_GEN_BATCH_ENTRY_SEPARATOR = "--mk-comp-db-entry"

def _comp_database_entry_path(identifier: str, src_path: str) -> str:
    return paths.join(identifier, "__comp_db__", src_path + ".comp_db.json")

def _create_comp_database_impl(
    actions: AnalysisActions,
    internal_tools: CxxInternalTools,
    identifier: str,
    src_compile_cmds: list[CxxSrcCompileCommand],
    db: OutputArtifact,
    entries: dict[str, OutputArtifact],
) -> list[Provider]:
    mk_comp_db = internal_tools.make_comp_db

    # Generate the per-source compilation DB entries and the compilation DB itself, in one action
    # for the whole target. Each entry is still its own output, but the inputs the sources'
    # compile commands carry (headers, toolchain files) are materialized once per target rather
    # than once per source; the tool reads only the argsfiles it expands. The batch file holds
    # each distinct compile command (one per source extension) once, as a separator line and its
    # arguments, and then, per source, a separator line, the index of its compile command, the
    # entry's path under the target's `__comp_db__` directory, the file name, its directory and
    # its own arguments. The command line names only the first entry, so it does not grow with
    # the number of sources.
    entries_as_input = []
    entry_outputs = []
    batch_args = cmd_args()
    compile_cmds = []
    anchor_entry = None
    for src_compile_cmd in src_compile_cmds:
        cdb_path = _comp_database_entry_path(identifier, src_compile_cmd.src.short_path)
        entry = entries.pop(cdb_path, None)
        if entry:
            if anchor_entry == None:
                # The tool strips this entry's path under `__comp_db__` from its full path to find
                # the directory every entry is written under.
                anchor_entry = cmd_args(entry, format = "--anchor-entry={}")
            cxx_compile_cmd = src_compile_cmd.cxx_compile_cmd
            cmd_index = None
            for index, known_cmd in enumerate(compile_cmds):
                if known_cmd == cxx_compile_cmd:
                    cmd_index = index
                    break
            if cmd_index == None:
                cmd_index = len(compile_cmds)
                compile_cmds.append(cxx_compile_cmd)
                batch_args.add(
                    _GEN_BATCH_CMD_SEPARATOR,
                    cxx_compile_cmd.base_compile_cmd,
                    cxx_compile_cmd.argsfile.cmd_form,
                )
            batch_args.add(
                _GEN_BATCH_ENTRY_SEPARATOR,
                str(cmd_index),
                src_compile_cmd.src.short_path + ".comp_db.json",
                src_compile_cmd.src.basename,
                cmd_args(src_compile_cmd.src, parent = 1),
                src_compile_cmd.args,
            )
            entry_outputs.append(entry)
            entries_as_input.append(entry.as_input())

    if entry_outputs:
        batch_file, macro_files = actions.write(
            identifier + ".cxx_comp_db_gen_batch",
            batch_args,
            allow_args = True,
        )
        cmd = cmd_args(
            mk_comp_db,
            "gen-batch",
            cmd_args(batch_file, format = "--batch={}"),
            anchor_entry,
            cmd_args(db, format = "--db={}"),
            hidden = [batch_args, entry_outputs] + macro_files,
        )
        actions.run(cmd, category = "cxx_compilation_database", identifier = identifier)
        return [EMPTY_DEFAULT_INFO]

    # No entries: write the empty compilation DB.
    cmd = cmd_args(mk_comp_db)
    cmd.add("merge")
    cmd.add(cmd_args(db, format = "--output={}"))

    cmd.add(
        at_argfile(
            actions = actions,
            name = identifier + ".cxx_comp_db_argsfile",
            args = entries_as_input,
        )
    )

    actions.run(cmd, category = "cxx_compilation_database_merge", identifier = identifier)

    return [EMPTY_DEFAULT_INFO]

_dynamic_compilation_database_rule = dynamic_actions(
    impl = _create_comp_database_impl,
    attrs = {
        "db": dynattrs.output(),
        "entries": dynattrs.dict(str, dynattrs.output()),
        "identifier": dynattrs.value(str),
        "internal_tools": dynattrs.value(CxxInternalTools),
        "src_compile_cmds": dynattrs.list(dynattrs.value(CxxSrcCompileCommand)),
    },
)

def _create_batched_compilation_database(ctx: AnalysisContext, src_compile_cmds: list[CxxSrcCompileCommand], identifier: str) -> DefaultInfo:
    actions = ctx.actions
    entries = []
    other_outputs = []
    seen = set()
    for entry in src_compile_cmds:
        src = entry.src
        key = _comp_database_entry_path(identifier, src.short_path)
        if key in seen:
            continue
        seen.add(key)
        compile_cmd = entry.cxx_compile_cmd
        entries.append({
            "arguments": cmd_args(compile_cmd.base_compile_cmd, compile_cmd.argsfile.compdb_cmd_form, entry.args),
            "directory": cmd_args(src, parent = 1),
            "filename": src.basename,
        })
        other_outputs.extend([src, compile_cmd.base_compile_cmd, compile_cmd.argsfile.cmd_form, cmd_args(entry.args)])

    manifest = actions.write_json(paths.join(identifier, "entries.json"), entries, with_inputs = True)
    db = actions.declare_output(paths.join(identifier, "compile_commands.json"), has_content_based_path = False)
    actions.run(
        cmd_args(
            get_cxx_toolchain_info(ctx).internal_tools.make_comp_db,
            "batch",
            cmd_args(db.as_output(), format = "--output={}"),
            manifest,
        ),
        category = "cxx_compilation_database_batch",
        identifier = identifier,
    )
    return DefaultInfo(default_output = db, other_outputs = other_outputs)

def create_compilation_database(ctx: AnalysisContext, src_compile_cmds: list[CxxSrcCompileCommand], identifier: str) -> DefaultInfo:
    if (
        identifier == "full-compilation-database"
        and _BATCH_COMPILATION_DATABASE
        and lazy.is_all(lambda entry: entry.cxx_compile_cmd.argsfile.compdb_cmd_form != None, src_compile_cmds)
    ):
        return _create_batched_compilation_database(ctx, src_compile_cmds, identifier)

    actions = ctx.actions

    # Generate the per-source compilation DB entries.
    entries = {}
    other_outputs = []

    for src_compile_cmd in src_compile_cmds:
        cdb_path = _comp_database_entry_path(identifier, src_compile_cmd.src.short_path)
        if cdb_path not in entries:
            entry = actions.declare_output(cdb_path, has_content_based_path = False)

            # Add all inputs the command uses to runtime files.
            other_outputs.append(entry)
            other_outputs.append(src_compile_cmd.src)
            other_outputs.append(src_compile_cmd.cxx_compile_cmd.base_compile_cmd)
            other_outputs.append(src_compile_cmd.cxx_compile_cmd.argsfile.cmd_form)
            entries[cdb_path] = entry.as_output()

    # Merge all entries into the actual compilation DB.
    db = actions.declare_output(paths.join(identifier, "compile_commands.json"), has_content_based_path = False)

    # We don't have any dynamic inputs here and use dynamic action purely as an optimization
    # so we don't occupy memory in analysis graph until we actually need compilation database.
    actions.dynamic_output_new(
        _dynamic_compilation_database_rule(
            db = db.as_output(),
            entries = entries,
            identifier = identifier,
            internal_tools = get_cxx_toolchain_info(ctx).internal_tools,
            src_compile_cmds = src_compile_cmds,
        ),
    )

    return DefaultInfo(default_output = db, other_outputs = other_outputs)

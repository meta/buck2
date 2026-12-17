# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is dual-licensed under either the MIT license found in the
# LICENSE-MIT file in the root directory of this source tree or the Apache
# License, Version 2.0 found in the LICENSE-APACHE file in the root directory
# of this source tree. You may select, at your option, one of the
# above-listed licenses.

# A stand-in for `python_library` with what `prelude//python/typecheck/batch.bxl`
# reads: `srcs`, and a `[typecheck]` subtarget whose default output is the type
# checker's report. Like the real rule, it can run the type check as a build
# validation that fails when the report has errors.

def _impl(ctx):
    if ctx.attrs.analysis_fails:
        fail("analysis fails on purpose")

    report = ctx.actions.declare_output("type_check_report.json")
    ctx.actions.run(
        cmd_args(
            "python.exe" if host_info().os.is_windows else "python3",
            "-c",
            "import json, sys\n"
            + "if sys.argv[2] == 'fail':\n"
            + "    sys.exit('the type checker failed')\n"
            + "errors = [{'line': 1, 'code': 'bad'}] if sys.argv[2] == 'errors' else []\n"
            + "open(sys.argv[1], 'w').write(json.dumps({'errors': errors}))\n",
            report.as_output(),
            ctx.attrs.report,
        ),
        category = "type_check",
        local_only = True,
    )

    providers = []
    if ctx.attrs.typing_validation:
        validation = ctx.actions.write_json(
            "type_check_validation.json",
            {
                "data": {
                    "message": "the type check found errors" if ctx.attrs.report == "errors" else None,
                    "status": "failure" if ctx.attrs.report == "errors" else "success",
                },
                "version": 1,
            },
        )
        providers.append(ValidationInfo(validations = [ValidationSpec(name = "typing", validation_result = validation)]))

    library = ctx.actions.write("library.txt", "")
    providers.append(
        DefaultInfo(
            default_output = library,
            sub_targets = {"typecheck": [DefaultInfo(default_output = report)]},
        )
    )
    return providers

python_library = rule(
    impl = _impl,
    attrs = {
        "analysis_fails": attrs.bool(default = False),
        "deps": attrs.list(attrs.dep(), default = []),
        # `clean`, `errors`: the report the type checker writes; `fail`: the
        # type checker fails and writes none.
        "report": attrs.enum(["clean", "errors", "fail"], default = "clean"),
        "srcs": attrs.list(attrs.source(), default = []),
        "typing_validation": attrs.bool(default = False),
    },
)

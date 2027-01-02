---
id: how_to_run_actions_based_on_the_content_of_artifact
title: How to run actions based on the content of artifact
---

import { FbInternalOnly } from 'docusaurus-plugin-internaldocs-fb/internal';

This guide shows you how to run actions that need to read artifact contents
first. You'll learn how to use
[dynamic actions](../../../rule_authors/dynamic_dependencies) to handle cases
where you need to read a file's content first.

Common examples include:

- Reading a dependency list file to determine compilation order
- Processing an index file to find required dependencies
- Parsing source files to discover header dependencies
- Reading configuration files to determine build parameters

## Steps

### 1. Identify and prepare your dynamic dependencies

First, determine which artifacts you need to read before running your action.
These will be your "dynamic" artifacts. For example:

- A dependency file listing required inputs
- A configuration file specifying build parameters
- A index file listing the dependencies

You need to either use BXL APIs to obtain your artifacts from the build graph,
or run actions to generate them.

### 2. Declare your output artifacts

Declare the outputs that your dynamic action will produce:

```python
actions = ctx.bxl_actions().actions
output = actions.declare_output("output.txt")
```

### 3. Define dynamic action

```python
MyData = record(prefix = str)

process_dynamic = bxl.dynamic_actions(
    impl = process_dynamic_impl,
    attrs = {
        "file": dynattrs.artifact_value(),
        "output": dynattrs.output(),
        "my_data": dynattrs.value(MyData)
    }
)
```

It needs a impl function which we will define in step 4 (in the file, the impl
function goes between `MyData` and `process_dynamic`), and attributes that you
want to passed in the dynamic actions includes the artifacts you want to read,
output artifacts you declared in step 2, and any other values you want to pass
in. You can using `dynattrs.value([type])` to pass in any type. More details for
dynamic attributes can be found [here](../../../api/build/dynattrs)

### 4. Define dynamic action impl function

We need to declare all arguments defined in step3 and bxl context.

**Note:** The name of the first argument in the impl function must be `bxl_ctx`.

We can read the `file` content by `read_string()` or `read_json()`. Details can
be found [here](../../../api/build/ArtifactValue/)

```python
def process_dynamic_impl(
    bxl_ctx: bxl.Context,          # BXL context
    file: ArtifactValue,           # Dynamic input to read
    output: OutputArtifact,        # Output to write
    my_data: MyData                # Additional args used in the dynamic action
):
    # Read content of dynamic artifact
    content = file.read_string()

    # Process content and run actions
    processed_content = my_data.prefix + content
    bxl_actions = bxl_ctx.bxl_actions().actions
    bxl_actions.write(output, processed_content)
    return []
```

### 5. Use it in your bxl main function

```python
def _main(ctx: bxl.Context):
    actions = ctx.bxl_actions().actions

    # Prepare input/output artifacts
    input_file = actions.write("input.txt", "hello")
    output = actions.declare_output("output.txt")

    actions.dynamic_output_new(
        process_dynamic(
            file = input_file,
            output = output.as_output(),
            my_data = MyData(prefix = "content: "),
        )
    )

    # Don't forgot ensure it to get the output to be materialized
    ctx.output.print(ctx.output.ensure(output))

main = bxl_main(
    impl = _main,
    cli_args = {},
)
```

Running the script prints the path of `output.txt`, which contains
`content: hello`.

## Building targets named in the file

`configured_targets()` and `analysis()` work in a dynamic action, so it can look
up targets whose labels it reads from a file. Use their outputs as inputs to an
action, and Buck2 builds them first. This impl function concatenates the outputs
of the targets listed in `file`, one label per line:

```python
def concat_impl(bxl_ctx: bxl.Context, file: ArtifactValue, output: OutputArtifact):
    inputs = []
    for label in file.read_string().splitlines():
        target = bxl_ctx.configured_targets(label)
        inputs += bxl_ctx.analysis(target).providers()[DefaultInfo].default_outputs

    script = 'out="$1"; shift; cat "$@" > "$out"'
    bxl_ctx.bxl_actions().actions.run(
        ["sh", "-c", script, "--", output, inputs],
        category = "concat",
    )
    return []
```

## Limitations

- `ctx.output` is not available from a dynamic lambda. This means you can’t
  ensure artifacts or print cached outputs within a dynamic lambda.
- Error messages from skipping incompatible targets are only emitted to the
  console, and not cached in the stderr
- `build()` is not available from a dynamic lambda. Use a target's outputs as
  action inputs instead, as shown [above](#building-targets-named-in-the-file).
- `bxl_actions` in a dynamic lambda always inherits the execution platform
  resolution of the root/parent BXL.
  - The expected usage of `bxl_actions` from within a dynamic lambda is to
    instantiate it without any named parameters, but the `exec_deps` and
    `toolchains` of the execution platform resolution are accessible, and return
    the same values as the root/parent BXL
- Profiling is not hooked up to dynamic BXL context

## Examples

Examples can be found at 'tests/core/bxl/test_dynamic_new_data/dynamic.bxl' of
buck2 repo folder.

<FbInternalOnly>

Run such command at `tests/core/bxl/test_dynamic_new_data/` to run the example
bxl script

```sh
buck2 bxl dynamic.bxl:basic
```

</FbInternalOnly>

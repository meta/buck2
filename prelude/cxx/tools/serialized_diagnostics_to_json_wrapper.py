# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is dual-licensed under either the MIT license found in the
# LICENSE-MIT file in the root directory of this source tree or the Apache
# License, Version 2.0 found in the LICENSE-APACHE file in the root directory
# of this source tree. You may select, at your option, one of the
# above-listed licenses.

import subprocess
import sys


def main() -> int:
    if len(sys.argv) < 3:
        print(
            "Usage: serialized_diagnostics_to_json_wrapper.py "
            "<serialized_diags_to_json> <output_json> <compile args...>",
            file=sys.stderr,
        )
        return 1
    serialized_diags_to_json = sys.argv[1]
    output_json = sys.argv[2]
    output_serialized = output_json + ".dia"
    compile_cmd = sys.argv[3:]

    result = subprocess.run(
        compile_cmd + ["--serialize-diagnostics", output_serialized]
    )
    if result.returncode == 0:
        with open(output_json, "w") as f:
            f.write("[]\n")
    else:
        with open(output_json, "w") as f:
            subprocess.run([serialized_diags_to_json, output_serialized], stdout=f)
    return result.returncode


if __name__ == "__main__":
    sys.exit(main())

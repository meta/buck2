#!/usr/bin/env fbpython
# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is dual-licensed under either the MIT license found in the
# LICENSE-MIT file in the root directory of this source tree or the Apache
# License, Version 2.0 found in the LICENSE-APACHE file in the root directory
# of this source tree. You may select, at your option, one of the
# above-listed licenses.

"""
A test executor that takes no request and reports nothing.

It exits, without an answer, once buck2 has sent it a request. Exiting any sooner could have
it gone before buck2 has connected to it, and buck2 then fails to launch it instead.
"""

import os
import sys

# buck2 talks gRPC to its test executor, so over HTTP/2: a preface, then frames that each
# start with 3 bytes of payload length, 1 byte of type and 5 more bytes.
_PREFACE = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n"
_FRAME_HEADER_SIZE = 9
# The type of the frame that opens a request.
_HEADERS = 1


def _read(fd: int, size: int) -> bytes:
    data = b""
    while len(data) < size:
        chunk = os.read(fd, size - len(data))
        if not chunk:
            sys.exit("buck2 closed the connection before it sent a request")
        data += chunk
    return data


def main() -> None:
    fd = int(sys.argv[sys.argv.index("--executor-fd") + 1])
    # buck2 hands the socket over in non-blocking mode.
    os.set_blocking(fd, True)

    _read(fd, len(_PREFACE))
    while True:
        header = _read(fd, _FRAME_HEADER_SIZE)
        if header[3] == _HEADERS:
            return
        _read(fd, int.from_bytes(header[:3], "big"))


if __name__ == "__main__":
    main()

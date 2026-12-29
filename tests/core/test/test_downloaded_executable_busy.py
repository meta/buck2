# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is dual-licensed under either the MIT license found in the
# LICENSE-MIT file in the root directory of this source tree or the Apache
# License, Version 2.0 found in the LICENSE-APACHE file in the root directory
# of this source tree. You may select, at your option, one of the
# above-listed licenses.

"""A test executor forked during a CAS download keeps the executable busy.

Two commands share one daemon, as they did in the builds that reported this.
One test downloads a tool from CAS and runs it in a local action, while the
other command makes the daemon fork another test executor. The fake CAS holds the
download open after the daemon has opened the file for writing, and a test
gate holds the executor child between fork and exec, which is the window a
large daemon spends copying page tables. Only the timing is arranged here.
The daemon, its embedded CAS client, the materializer, the fork, and the
forkserver spawn are all the real ones.
"""

from __future__ import annotations

import asyncio
import hashlib
import tempfile
from collections.abc import AsyncIterator
from pathlib import Path

from buck2.tests.e2e_util.api.buck import Buck
from buck2.tests.e2e_util.api.buck_result import BuckException
from buck2.tests.e2e_util.buck_workspace import buck_test, BuckTestCase
from grpc import aio  # @manual=fbsource//third-party/pypi/grpcio:grpcio
from remote_execution.re_cas_common.grpc.proto import (  # @manual=fbcode//remote_execution/re_cas_common/grpc/proto:remote_execution-py-no-grpc
    bytestream_pb2 as bs,
    bytestream_pb2_grpc as bs_grpc,
    remote_execution_pb2 as cas,
    remote_execution_pb2_grpc as cas_grpc,
)

# Large enough to arrive in more than one frame, and well under the size where
# the CAS client stops using plain gRPC for a file.
TOOL = b'#!/bin/sh\ncp "$1" "$2"\n# ' + b"x" * 65536 + b"\n"
_HASH = hashlib.sha1(
    TOOL
).hexdigest()  # patternlint-disable-line poor-choice-of-hash-function
DIGEST = (_HASH, len(TOOL))


class FakeCas(cas_grpc.ContentAddressableStorageServicer):
    def __init__(self) -> None:
        self.blobs: dict[tuple[str, int], bytes] = {DIGEST: TOOL}

    async def BatchUpdateBlobs(
        self, request: cas.BatchUpdateBlobsRequest, context: aio.ServicerContext
    ) -> cas.BatchUpdateBlobsResponse:
        for blob in request.requests:
            self.blobs[(blob.digest.hash, blob.digest.size_bytes)] = blob.data
        return cas.BatchUpdateBlobsResponse(
            responses=[
                cas.BatchUpdateBlobsResponse.Response(digest=blob.digest)
                for blob in request.requests
            ]
        )

    async def GetBlobsTTL(
        self, request: cas.GetBlobsTTLRequest, context: aio.ServicerContext
    ) -> cas.GetBlobsTTLResponse:
        return cas.GetBlobsTTLResponse(
            blob_digests_with_ttl=[
                cas.DigestWithTTL(
                    digest=digest,
                    ttl=86400 if (digest.hash, digest.size_bytes) in self.blobs else -1,
                )
                for digest in request.blob_digests
            ]
        )

    async def FindMissingBlobs(
        self, request: cas.FindMissingBlobsRequest, context: aio.ServicerContext
    ) -> cas.FindMissingBlobsResponse:
        return cas.FindMissingBlobsResponse(
            missing_blob_digests=[
                digest
                for digest in request.blob_digests
                if (digest.hash, digest.size_bytes) not in self.blobs
            ]
        )

    async def ExtendBlobsTTL(
        self, request: cas.ExtendBlobsTTLRequest, context: aio.ServicerContext
    ) -> cas.ExtendBlobsTTLResponse:
        return cas.ExtendBlobsTTLResponse()


class PausingByteStream(bs_grpc.ByteStreamServicer):
    """Serves the tool, and holds its download open partway through."""

    def __init__(self, storage: FakeCas) -> None:
        self.storage = storage
        self.paused = asyncio.Event()
        self.resume = asyncio.Event()
        self.resources: list[str] = []

    async def BatchRead(
        self, request: bs.BatchReadRequest, context: aio.ServicerContext
    ) -> AsyncIterator[bs.BatchReadResponse]:
        self.resources.extend(request.resources)
        for index, resource in enumerate(request.resources):
            # remote_execution/blobs/<hash>/<size>
            digest_hash, size = resource.split("/")[-2:]
            key = (digest_hash, int(size))
            data = self.storage.blobs.get(key)
            if data is None:
                response = bs.BatchReadResponse(resource_index=index)
                response.status.code = 5  # NOT_FOUND
                response.status.message = f"unknown blob {resource}"
                yield response
                continue
            head, tail = data[:4096], data[4096:]
            yield bs.BatchReadResponse(
                resource_index=index, frame=head, last_frame=not tail
            )
            if key == DIGEST and tail and not self.resume.is_set():
                # The CAS client opens the file for writing before it sends
                # this request, so the daemon holds a writer from here until
                # it closes the file at the end of the download.
                self.paused.set()
                await self.resume.wait()
            if tail:
                yield bs.BatchReadResponse(
                    resource_index=index, frame=tail, last_frame=True
                )


async def wait_for(path: Path, what: str, command: asyncio.Task) -> None:
    for _ in range(600):
        if path.exists():
            return
        if command.done():
            # Surface whatever ended the command instead of timing out.
            await command
            raise AssertionError(f"the command ended before {what}")
        await asyncio.sleep(0.1)
    raise AssertionError(f"{what} did not happen within a minute")


class DownloadedExecutableBusyTest(BuckTestCase):
    @buck_test(skip_for_os=["darwin", "windows"])
    async def test_executor_forked_during_download_keeps_executable_busy(
        self, buck: Buck
    ) -> None:
        storage = FakeCas()
        stream = PausingByteStream(storage)
        server = aio.server()
        cas_grpc.add_ContentAddressableStorageServicer_to_server(storage, server)
        bs_grpc.add_ByteStreamServicer_to_server(stream, server)
        port = server.add_insecure_port("127.0.0.1:0")
        await server.start()

        gate_dir = tempfile.TemporaryDirectory()
        gate = Path(gate_dir.name) / "executor"
        config_path = buck.cwd / ".buckconfig"
        config = config_path.read_text()
        first = None
        second = None
        try:
            # The endpoint and the gate are daemon settings, so both have to
            # be in place before the first command starts the daemon.
            config_path.write_text(
                config
                + "\n[buck2_re_client]\n"
                + f"cas_address = unix+x2pagent:cas-fixture/127.0.0.1:{port}\n"
                + "use_manifold_rich_client_new = false\n"
            )
            buck.set_env("BUCK2_TEST_EXECUTOR_FORK_GATE", str(gate))

            # Both commands carry the same config. A command that changes
            # the config waits for the earlier command's transaction, which
            # would keep the executor from forking during the download.
            configs = [
                "-c",
                f"test.digest={DIGEST[0]}:{DIGEST[1]}",
            ]
            first = asyncio.ensure_future(
                buck.test("//:run_downloaded", "--no-remote-cache", *configs)
            )
            # The first command's executor is held at the same gate. Let it
            # start; it forked before the download, so it holds no writer.
            await wait_for(Path(f"{gate}.started"), "the first executor fork", first)
            Path(f"{gate}.release").touch()
            # A command that ends first never asked CAS for the tool.
            done, _ = await asyncio.wait(
                {first, asyncio.ensure_future(stream.paused.wait())},
                timeout=120,
                return_when=asyncio.FIRST_COMPLETED,
            )
            if first in done:
                await first
                raise AssertionError("the command finished without downloading")
            self.assertTrue(stream.paused.is_set(), "the download did not start")
            Path(f"{gate}.started").unlink()
            Path(f"{gate}.release").unlink()

            # A second command on the same daemon forks the test executor
            # while the daemon still holds the tool open for writing. The
            # child inherits that writer and stops before exec, where a
            # large daemon would still be copying page tables.
            second = asyncio.ensure_future(
                buck.test(
                    "//:ok",
                    "--no-remote-cache",
                    *configs,
                )
            )
            await wait_for(Path(f"{gate}.started"), "the executor fork", second)

            # The download now finishes and the daemon closes the file. The
            # only writer left is the one the executor child inherited.
            stream.resume.set()

            # Known bug: the daemon reports the file ready while that child
            # still holds it, and the local action cannot start the tool.
            with self.assertRaises(BuckException) as failure:
                await asyncio.wait_for(first, 120)
            self.assertIn("Text file busy", failure.exception.stderr)
            self.assertIn(
                f"remote_execution/blobs/{DIGEST[0]}/{DIGEST[1]}", stream.resources
            )
        finally:
            # Whatever happened above, let the child exec and both commands
            # end, so nothing is left holding the daemon.
            stream.resume.set()
            Path(f"{gate}.release").touch()
            for command in (first, second):
                if command is not None and not command.done():
                    # The other command's own outcome does not matter here.
                    await asyncio.gather(command, return_exceptions=True)
            await buck.kill()
            await server.stop(0)
            config_path.write_text(config)
            gate_dir.cleanup()

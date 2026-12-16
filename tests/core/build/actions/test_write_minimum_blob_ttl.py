# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is dual-licensed under either the MIT license found in the
# LICENSE-MIT file in the root directory of this source tree or the Apache
# License, Version 2.0 found in the LICENSE-APACHE file in the root directory
# of this source tree. You may select, at your option, one of the
# above-listed licenses.

from __future__ import annotations

from collections import Counter

from buck2.tests.e2e_util.api.buck import Buck
from buck2.tests.e2e_util.api.buck_result import BuckResult
from buck2.tests.e2e_util.buck_workspace import buck_test, BuckTestCase
from grpc import aio  # @manual=fbsource//third-party/pypi/grpcio:grpcio
from remote_execution.re_cas_common.grpc.proto import (  # @manual=fbcode//remote_execution/re_cas_common/grpc/proto:remote_execution-py-no-grpc
    remote_execution_pb2 as cas,
    remote_execution_pb2_grpc as cas_grpc,
)


class WriteProbeCas(cas_grpc.ContentAddressableStorageServicer):
    def __init__(self) -> None:
        self.blobs: dict[tuple[str, int], bytes] = {}
        self.queries: Counter[tuple[str, int]] = Counter()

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
        answers = []
        for digest in request.blob_digests:
            key = (digest.hash, digest.size_bytes)
            self.queries[key] += 1
            answers.append(
                cas.DigestWithTTL(digest=digest, ttl=7200 if key in self.blobs else -1)
            )
        return cas.GetBlobsTTLResponse(blob_digests_with_ttl=answers)


def probe_counts(result: BuckResult) -> tuple[int, int]:
    snapshot = result.invocation_record()["last_snapshot"]
    return (
        snapshot.get("re_presence_check_digests_queried", 0),
        snapshot.get("re_presence_check_digest_answers", 0),
    )


class WriteMinimumBlobTtlTest(BuckTestCase):
    @buck_test(write_invocation_record=True)
    async def test_write_probes_respect_minimum_blob_ttl(self, buck: Buck) -> None:
        for minimum_ttl in (None, 43200):
            with self.subTest(minimum_ttl=minimum_ttl):
                await self.check_write_probe(buck, minimum_ttl)

    async def check_write_probe(self, buck: Buck, minimum_ttl: int | None) -> None:
        content = f"content with minimum TTL {minimum_ttl}"
        payload = content.encode()
        storage = WriteProbeCas()
        server = aio.server()
        cas_grpc.add_ContentAddressableStorageServicer_to_server(storage, server)
        port = server.add_insecure_port("127.0.0.1:0")
        await server.start()
        config_path = buck.cwd / ".buckconfig"
        config = config_path.read_text()
        cas_config = (
            "\n[buck2_re_client]\n"
            f"cas_address = unix+x2pagent:cas-fixture/127.0.0.1:{port}\n"
            "use_manifold_rich_client_new = false\n"
        )
        if minimum_ttl is not None:
            cas_config += f"minimal_blob_ttl_seconds = {minimum_ttl}\n"
        try:
            # The endpoint and TTL are daemon settings, not invocation overrides.
            config_path.write_text(config + cas_config)
            args = [
                "--materializations=none",
                "--setting",
                "write_actions.cas_probe=true",
                "--setting",
                "write_actions.cache=off",
                "-c",
                f"test.content={content}",
            ]
            buck.set_env("BUCK2_TEST_LOW_PASS_FILTER_CAPACITY", "0")
            seed = await buck.build("//:write", *args)
            self.assertIn(
                payload,
                storage.blobs.values(),
                f"Buck uploaded the blob; probes={probe_counts(seed)}, "
                f"server queries={storage.queries}, received={storage.blobs}, stderr={seed.stderr}",
            )
            digest = next(
                key for key, value in storage.blobs.items() if value == payload
            )

            # Start with a fresh embedded CAS client so that its upload cache cannot supply
            # the normal fresh-upload TTL instead of the fixture's two-hour TTL.
            await buck.kill()
            # Separate actions with the same content exercise the probe twice without DICE
            # reusing the first action's result.
            seed_query_count = storage.queries[digest]
            recorded = await buck.build("//:write_again", *args)
            query_count = storage.queries[digest]
            self.assertEqual(
                query_count - seed_query_count, 1, "the fixture supplied the TTL"
            )
            queried, local = probe_counts(recorded)
            probed = await buck.build("//:write_last", *args)
            queried_after, local_after = probe_counts(probed)
            self.assertEqual(
                queried_after - queried + local_after - local, 1, "the second probe ran"
            )

            # Known bug: the daemon also skips the CAS with a 12-hour minimum.
            self.assertEqual(storage.queries[digest] - query_count, 0)
        finally:
            try:
                await buck.kill()
            finally:
                await server.stop(0)
                config_path.write_text(config)

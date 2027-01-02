---
id: remote_execution
title: Remote Execution
---

Buck2 can use services that expose
[Bazel's remote execution API](https://github.com/bazelbuild/remote-apis) in
order to run actions remotely.

Buck2 projects have been successfully tested for remote execution against
[EngFlow](https://www.engflow.com/),
[BuildBarn](https://github.com/buildbarn/bb-remote-execution) and
[BuildBuddy](https://www.buildbuddy.io). Sample project configurations for those
providers are available under
[examples/remote_execution](https://github.com/facebook/buck2/tree/main/examples/remote_execution).

## RE configuration in `.buckconfig`

Configuration for remote execution can be found under `[buck2_re_client]` in
`.buckconfig`.

Keys supported include:

- `engine_address` - address to your RE's engine.
- `action_cache_address` - address to your action cache endpoint.
- `cas_address` - address to your content-addressable storage (CAS) endpoint.
- `tls_ca_certs` - path to a CA certificates bundle. This must be PEM-encoded.
  If none is set, a default bundle will be used. This path contains environment
  variables using shell interpolation syntax (i.e. $VAR). They will be
  substituted before reading the file.
- `tls_client_cert` - path to a client certificate (and intermediate chain), as
  well as its associated private key. This must be PEM-encoded. This path can
  contain environment variables using shell interpolation syntax (i.e. $VAR).
  They will be substituted before reading the file.
- `http_headers` - HTTP headers to inject in all requests to RE. This is a
  comma-separated list of `Header: Value` pairs. Minimal validation of those
  headers is done here. This can contain environment variables using shell
  interpolation syntax ($VAR). They will be substituted before reading the file.
- `instance_name` - an instance name to pass on execution, action cache, and CAS
  requests.

Buck2 uses `SHA256` for all its hashing by default. If your RE engine requires
something else, this can be configured in `.buckconfig` as follows:

```ini
[buck2]
# Accepts BLAKE3, SHA1, or SHA256
digest_algorithms = BLAKE3
```

The RE engine and its cache have to support the digest function that Buck2
uses. Buck2 asks them which digest functions they support, and an action fails
when it needs a server that does not list the function.

## RE platform configuration

Next, your build will need an
[execution platform](../concepts/glossary.md#execution-platform)
that specifies how and where actions should be executed. For a sample platform
definition that sets up an execution platform to utilize RE, take a look at the
[EngFlow example](https://github.com/facebook/buck2/blob/main/examples/remote_execution/engflow/platforms/defs.bzl),
[BuildBarn example](https://github.com/facebook/buck2/blob/main/examples/remote_execution/buildbarn/platforms/defs.bzl),
or the
[BuildBuddy example](https://github.com/facebook/buck2/blob/main/examples/remote_execution/buildbuddy/platforms/defs.bzl).

To enable remote execution, configure the following fields in
[CommandExecutorConfig](../api/build/CommandExecutorConfig.md)
as follows:

- `remote_enabled` - set to `True`.
- `local_enabled` - set to `True` if you also want to run actions locally.
- `use_limited_hybrid` - set to `False` unless you want to exclusively run
  remotely when possible.
- `remote_execution_properties` - other additional properties.
  - If the RE engine requires a container image, this can be done by setting
    `container-image` to an image URL, as is done in the example above.

## Remote caching without remote execution

Buck2 can use a remote cache on its own, with every action still run locally.
The server needs the action cache, CAS and capabilities services of the
[remote execution API](https://github.com/bazelbuild/remote-apis), and the
ByteStream service for large files.
[bazel-remote](https://github.com/buchgr/bazel-remote) provides all of them. For
a server without the capabilities service, set `capabilities = false` under
`[buck2_re_client]`. A cache like this is a low-effort way to share build
results between checkouts on one machine, or across a small team.

Start the cache, here bazel-remote with its gRPC endpoint on port 9092:

```sh
bazel-remote --dir ~/.cache/bazel-remote --max_size 20 \
    --grpc_address 127.0.0.1:9092 --http_address 127.0.0.1:8080
```

Both addresses are local because bazel-remote accepts reads and writes from
anyone who can reach it unless authentication is configured. Set up
authentication and TLS before you share it over a network.

Then point Buck2 at it in `.buckconfig`, or in `.buckconfig.local` to keep the
setting to one checkout:

```ini
[buck2_re_client]
action_cache_address = grpc://127.0.0.1:9092
cas_address = grpc://127.0.0.1:9092
# Required even when nothing runs remotely. Buck2 asks this address for the
# server's capabilities but sends it no actions to run.
engine_address = grpc://127.0.0.1:9092
# bazel-remote serves plain gRPC unless it is given a TLS certificate.
tls = false

[buck2]
# Upload the results of actions that don't set `allow_cache_upload` themselves.
default_allow_cache_upload = true
```

In the execution platform, run actions locally and enable the cache:

```python
CommandExecutorConfig(
    local_enabled = True,
    remote_enabled = False,
    # Look up action results in the cache before running an action.
    remote_cache_enabled = True,
    # Upload the results of local actions to the cache.
    allow_cache_uploads = True,
)
```

The result of a run action is uploaded only when the platform sets
`allow_cache_uploads` and the action allows it: through its own
`allow_cache_upload` argument, or through `buck2.default_allow_cache_upload`
when it doesn't set one. To only read from the cache, for example when CI fills
a shared one, set `allow_cache_uploads = False` in the platform.

Buck2 restarts its daemon when `[buck2_re_client]` changes in `.buckconfig` or
`.buckconfig.local`. If you change it in a file that one of those includes, run
`buck2 kill` for the change to take effect.

A cache key covers an action's command line, declared inputs and the environment
variables that the action sets. It does not cover variables that a local action
inherits from the host, such as `PATH` or `LANG`, or tools and headers that it
finds on the host. Share a cache only between machines where these match, or use
hermetic toolchains and set the variables that affect outputs in the action.

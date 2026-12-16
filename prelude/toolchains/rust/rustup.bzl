# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is dual-licensed under either the MIT license found in the
# LICENSE-MIT file in the root directory of this source tree or the Apache
# License, Version 2.0 found in the LICENSE-APACHE file in the root directory
# of this source tree. You may select, at your option, one of the
# above-listed licenses.

"""A Rust toolchain from the Rust project's prebuilt distribution.

`rustup_rust_toolchain` downloads the compiler and standard library that
`rustup` would install, and turns the standard library's rlibs into explicit
sysroot deps, so the toolchain can use `advanced_unstable_linking` without
building the standard library from source:

```bzl
load("@prelude//toolchains:rust.bzl", "rustup_rust_toolchain")

rustup_rust_toolchain(
    name = "rust",
    channel = "1.100.0",
    # curl https://static.rust-lang.org/dist/channel-rust-1.100.0.toml.sha256
    manifest_sha256 = "3051e859570f64a8c5acb9d09e87425db52c7d97287c67e8f6d57d7d34ef9258",
    visibility = ["PUBLIC"],
)
```

`channel` is of the form: `stable`, `beta`, `nightly`, `1.100` or `1.100.0`,
each optionally followed by `-YYYY-MM-DD`. Point `dist_server` at
`https://dev-static.rust-lang.org` to test a release before it is published.
"""

load(
    "@prelude//toolchains/rust:sysroot.bzl",
    "PrebuiltRustCompilerInfo",
    "prebuilt_sysroot_attrs",
    "prebuilt_sysroot_providers",
    "prebuilt_sysroot_rust_toolchain",
)
load("@prelude//toolchains/rust:triple.bzl", "DEFAULT_TARGET_TRIPLE")

_STATIC_DIST_SERVER = "https://static.rust-lang.org"

_CHANNEL_REGEX = regex(r"^[^-]+(-\d{4}-\d{2}-\d{2})?$")

def _manifest_url(dist_server: str, channel: str) -> str:
    if not _CHANNEL_REGEX.match(channel):
        fail("channel `{}`: expected a channel like `stable` or `1.100.0`, optionally followed by `-YYYY-MM-DD`".format(channel))
    name, _, date = channel.partition("-")
    if date:
        return "{}/dist/{}/channel-rust-{}.toml".format(dist_server, date, name)
    return "{}/dist/channel-rust-{}.toml".format(dist_server, name)

def _component_url(manifest: str, manifest_url: str, dist_server: str, package: str, triple: str) -> (str, str):
    """Returns the URL and SHA-256 of `package` for `triple`."""
    section = manifest.partition("\n[pkg.{}.target.{}]\n".format(package, triple))[2].partition("\n[")[0]
    fields = {}
    for line in section.splitlines():
        key, _, value = line.partition(" = ")
        fields[key] = value.strip('"')
    if fields.get("available") != "true":
        fail("`{}` is not available for `{}` in {}".format(package, triple, manifest_url))
    if "xz_url" in fields:
        url, sha256 = fields["xz_url"], fields["xz_hash"]
    else:
        url, sha256 = fields["url"], fields["hash"]
    if url.startswith(_STATIC_DIST_SERVER + "/"):
        url = dist_server + url.removeprefix(_STATIC_DIST_SERVER)
    return url, sha256

def _download(ctx: AnalysisContext, components: list[str]) -> Artifact:
    """Downloads `components` for `ctx.attrs.triple` and unpacks them into one directory."""
    manifest = ctx.actions.download_file(
        "channel-rust.toml",
        ctx.attrs.manifest_url,
        sha256 = ctx.attrs.manifest_sha256,
        # Content-based paths need a SHA-1, which rustup's manifests don't have.
        has_content_based_path = False,
    )
    manifest_url = ctx.attrs.manifest_url
    dist_server = ctx.attrs.dist_server
    triple = ctx.attrs.triple
    archives = []
    for component in components:
        archive = ctx.actions.declare_output(component + ".tar", has_content_based_path = False)

        def download(ctx, artifacts, outputs, component = component, archive = archive):
            url, sha256 = _component_url(artifacts[manifest].read_string(), manifest_url, dist_server, component, triple)
            ctx.actions.download_file(outputs[archive], url, sha256 = sha256)

        ctx.actions.dynamic_output(
            dynamic = [manifest],
            inputs = [],
            outputs = [archive.as_output()],
            f = download,
        )
        archives.append(archive)

    out = ctx.actions.declare_output("dist", dir = True)
    ctx.actions.run(
        cmd_args(ctx.attrs._prebuilt_sysroot_tool[RunInfo], "extract", "--out", out.as_output(), archives),
        category = "rustup_extract",
    )
    return out

def _rustup_compiler_impl(ctx: AnalysisContext) -> list[Provider]:
    # Clippy unpacks next to rustc, where it finds rustc's libraries.
    dist = _download(ctx, ["rustc", "clippy-preview"])
    exe = ".exe" if "windows" in ctx.attrs.triple else ""
    tools = {tool: RunInfo(args = cmd_args(dist.project("bin/" + tool + exe), hidden = dist)) for tool in ["clippy-driver", "rustc", "rustdoc"]}
    return [
        DefaultInfo(
            default_output = dist,
            sub_targets = {tool: [DefaultInfo(), run_info] for tool, run_info in tools.items()},
        ),
        PrebuiltRustCompilerInfo(
            clippy_driver = tools["clippy-driver"],
            local_only = False,
            rustc = tools["rustc"],
            rustdoc = tools["rustdoc"],
        ),
    ]

def _rustup_sysroot_impl(ctx: AnalysisContext) -> list[Provider]:
    return prebuilt_sysroot_providers(ctx, _download(ctx, ["rust-std"]))

_download_attrs = {
    "dist_server": attrs.string(),
    "manifest_sha256": attrs.string(),
    "manifest_url": attrs.string(),
    "triple": attrs.string(),
    "_prebuilt_sysroot_tool": attrs.default_only(attrs.exec_dep(providers = [RunInfo], default = "prelude//rust/tools:prebuilt_sysroot")),
}

_rustup_compiler = rule(
    impl = _rustup_compiler_impl,
    attrs = _download_attrs,
)

_rustup_sysroot = rule(
    impl = _rustup_sysroot_impl,
    attrs = _download_attrs | prebuilt_sysroot_attrs,
)

def rustup_rust_toolchain(
    name: str,
    channel: str,
    manifest_sha256: str,
    dist_server: str = _STATIC_DIST_SERVER,
    host_triple: typing.Any = None,
    target_triple: typing.Any = None,
    **kwargs,
):
    """Defines the toolchain `name` and the targets it is made of, `name-*`.

    `host_triple` and `target_triple` default to the triple of the
    execution and target platform's OS and CPU, read from `prelude//os` and
    `prelude//cpu` constraints. `kwargs` are toolchain attributes like
    `rustc_flags` or `default_edition`.
    """
    dist_server = dist_server.removesuffix("/")
    download = {
        "dist_server": dist_server,
        "manifest_sha256": manifest_sha256,
        "manifest_url": _manifest_url(dist_server, channel),
    }
    compiler = ":{}-rustc".format(name)
    sysroot = ":{}-sysroot".format(name)
    _rustup_compiler(name = compiler[1:], triple = host_triple or DEFAULT_TARGET_TRIPLE, **download)
    _rustup_sysroot(name = sysroot[1:], compiler = compiler, triple = target_triple or DEFAULT_TARGET_TRIPLE, **download)
    prebuilt_sysroot_rust_toolchain(name = name, compiler = compiler, sysroot = sysroot, **kwargs)

---
id: install
title: Installing Buck2
---

import { FbInternalOnly } from 'docusaurus-plugin-internaldocs-fb/internal';

<FbInternalOnly>

<h2>Internal Meta User</h2>

For Internal Meta Users, Buck2 is already configured and available for you.
Simply cloning the
[`fbsource`](https://www.internalfb.com/wiki/Repositories/fbsource/#cloning)
repository is all that's required to get started; no separate installation steps
for Buck2 are necessary.

If you have any issues, please check [here](../../users/faq/meta_installation).

</FbInternalOnly>

## Installing Buck2

On Linux and macOS, install the latest prebuilt `buck2` with:

```sh
curl -fsSL https://raw.githubusercontent.com/facebook/buck2/main/install.sh | sh
```

The script installs `buck2` into `~/.local/bin`, or into `BUCK2_INSTALL_DIR` if
set, and tells you if that directory is not on your `PATH`. Set
`BUCK2_VERSION` to a release tag to install that release instead of `latest`.
It needs `curl` or `wget`, and `zstd` or Python 3.14+ to unpack the binary.

On Windows, download `buck2-x86_64-pc-windows-msvc.exe.zst` (or the `aarch64`
one) from the
[`latest` release page](https://github.com/facebook/buck2/releases/tag/latest),
unpack it with `zstd -d`, rename it to `buck2.exe` and put it on your `PATH`.
That page has the executables for every supported platform.

Additionally, for each bi-monthly release there is a
[dotslash](https://dotslash-cli.com) file that is appropriate for committing to
a repository. This will automatically fetch the correct version and architecture
for each user, and ensures a consistent build environment for each commit in the
repo.

If no prebuilt binary is available for your platform — or you want to hack on
Buck2 itself — see [Building from Source](#building-from-source) below.

## Building from Source

Buck2 currently requires a nightly Rust toolchain. The simplest setup is via
[rustup](https://rustup.rs/), which provisions the right `rustc`/`cargo` for
you. Once it's installed, install the toolchain:

```sh
rustup install nightly-2026-09-24
```

Before building, set the `RUSTFLAGS` environment variable. `--cfg tokio_unstable`
enables the unstable Tokio features that Buck2 relies on.

Linux

```sh
export RUSTFLAGS="--cfg tokio_unstable"
```

macOS

```sh
export RUSTFLAGS="--cfg tokio_unstable"
```

Windows PowerShell

```powershell
$Env:RUSTFLAGS="--cfg tokio_unstable"
```

Then, in the same shell, build and install `buck2` directly from GitHub:

```sh
cargo +nightly-2026-09-24 install --git https://github.com/facebook/buck2.git buck2
```

This installs `buck2` into a suitable directory such as `$HOME/.cargo/bin`,
which you should add to your `$PATH`:

Linux / macOS

```sh
export PATH=$HOME/.cargo/bin:$PATH
```

Windows Powershell

```powershell
$Env:PATH += ";$HOME\.cargo\bin"
```

Verify the install with `buck2 --help`.

To hack on Buck2, build from a clone of the repo instead:

```sh
git clone https://github.com/facebook/buck2.git
cd buck2/
cargo install --path=app/buck2
```

### Using Nix

Most [Nix](https://nixos.org/nix) users provision tools directly with Nix
itself, rather than rustup. The Buck2 source ships a `flake.nix` that exposes a
`cargo`/`rustc` development shell:

```sh
git clone https://github.com/facebook/buck2.git
cd buck2/
nix develop . # add 'rustc' and 'cargo' to $PATH
cargo build --release --bin=buck2
```

A Nix package (e.g. `nix build .#buck2`) does not yet exist; see `buck2` in
nixpkgs for inspiration for writing one. An `.envrc` using the Nix flake is
provided for `direnv` users — `direnv allow` will give a usable development
environment.

### `protoc` on non-Tier-1 platforms

Buck2 uses Protocol Buffers extensively, both internally and to talk to remote
systems for things like Remote Execution. Compiling the `.proto` files needs
the `protoc` compiler.

On Linux (aarch64/x86_64), Windows, and macOS the `cargo` build pulls a
prebuilt `protoc` from the
[`protoc-bin-vendored`](https://crates.io/crates/protoc-bin-vendored) crate, so
no setup is required.

On other operating systems, install `protoc` from another source (out of scope
here) and point the build at it before running `cargo build`:

- `BUCK2_BUILD_PROTOC` — path to the `protoc` binary
- `BUCK2_BUILD_PROTOC_INCLUDE` — path to the protocol buffers header directory

For example, with protobuf installed under `/opt/protobuf`:

```bash
export BUCK2_BUILD_PROTOC=/opt/protobuf/bin/protoc
export BUCK2_BUILD_PROTOC_INCLUDE=/opt/protobuf/include
```

### Building Buck2 with Buck2

See [Bootstrapping](../about/bootstrapping.md) for details. The gist:

```sh
reindeer --third-party-dir shim/third-party/rust buckify
buck2 build //:buck2
```

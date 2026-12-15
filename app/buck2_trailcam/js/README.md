# buck2-trailcam

The host-independent part of Trailcam, the Buck2 build invocation viewer:
event log decoding (streaming zstd + protobuf, web workers, IndexedDB cache)
and the React components that render an invocation.

Everything in here stays free of host specifics so that the same code can be
served by different hosts:

- the Nest app in the parent directory, which adds Meta auth, Manifold and
  Scuba backed API routes, and InternGraph-only panels. It compiles these
  sources directly through the `@trailcam/*` path alias in its `tsconfig.json`;
- `buck2 log trailcam`, which embeds the standalone bundle in the buck2 binary
  and serves a local event log;
- open-source deployments with their own log storage.

Concretely: no imports from outside this directory, no `@nest/*` or `next/*`
imports, no hard-coded URLs. Data comes through `TrailcamBackend`
(`src/backend.ts`); host-only UI comes through the slots on `InvocationView`.
`src/index.ts` is the surface hosts build on.

## Standalone bundle

`src/standalone/` is the entry point for hosts that serve a static bundle. It
expects the two routes documented in `src/standalone/localBackend.ts`.

```
yarn install          # see below for the offline mirror inside fbsource
yarn build            # dist/
yarn check            # tsc
yarn test             # vitest
yarn dev              # dev server, proxying /api to a running buck2 log trailcam
```

Inside fbsource the package manager is yarn classic and the Buck build
installs from the offline mirror, which `nest/.yarnrc` turns off for
everything under `nest/`. To install the same way, point yarn at it
explicitly:

```
YARN_YARN_OFFLINE_MIRROR=$(sl root)/xplat/third-party/yarn/offline-mirror \
  $(sl root)/xplat/third-party/yarn/yarn install --offline
```

The lockfile's resolved URLs name `registry.x2p.facebook.net`, Meta's mirror
of the public registry, which serves the same tarballs under the same paths.
Outside fbsource, replace that host with `registry.yarnpkg.com` before
installing.

The Buck build of the bundle is `fbcode//buck2/app/buck2_trailcam:bundle_tar`,
next to its consumer; the parent directory's BUCK file only exposes these
sources and the lockfile. There is no BUCK file in here on purpose: it would
make `core/` a separate Buck package and hide it from the Nest app's source
glob.

## Changing a dependency

Inside fbsource, every tarball that `yarn.lock` names has to be in the
offline mirror, because the Buck build installs from nothing else. Choose a
version whose tarball is already there, and use the `resolutions` in
`package.json` to keep the transitive versions it brings on tarballs that are
there too. Anything else means adding the tarball to the mirror. A scoped
package's tarball is named `@scope-name-version.tgz`:

```
ls $(sl root)/xplat/third-party/yarn/offline-mirror | grep -E '^(vite|@vitest-mocker)-[0-9]'
```

`--offline` does not look in the mirror for a version that the lockfile does
not already name, and fails with `Couldn't find any versions`. After editing
`package.json`, resolve against the registry instead, from this directory so
that yarn reads `nest/.npmrc`:

```
$(sl root)/xplat/third-party/yarn/yarn install --ignore-scripts
```

The entries this adds name `registry.facebook.net`; change that host to
`registry.x2p.facebook.net`, like the rest of the file. Then build
`fbcode//buck2/app/buck2_trailcam:bundle_tar`, which installs from the mirror
alone and fails with `Key "<tarball>" was not found` when a tarball is
missing from it. A local `--offline` install does not check this: what the
mirror lacks it takes from yarn's cache, and copies into the mirror.

`yarn audit` lists the advisories that apply to the versions in the lockfile.

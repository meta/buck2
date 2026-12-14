/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

use std::collections::hash_map::Entry;
use std::sync::Arc;
use std::sync::LazyLock;
use std::sync::OnceLock;

use buck2_core::cells::cell_path::CellPath;
use buck2_core::package::PackageLabel;
use buck2_core::package::package_relative_path::PackageRelativePath;
use buck2_hash::BuckMutMap;
use buck2_hash::BuckMutSet;
use dice::DiceTransaction;
use dice::LinearRecomputeDiceComputations;
use dice_futures::drop::DropTogether;
use dice_futures::spawn::spawn_dropcancel;
use dupe::Dupe;
use futures::Stream;
use futures::StreamExt;
use futures::channel::mpsc;
use futures::future::BoxFuture;
use futures::future::FutureExt;
use futures::stream::FuturesUnordered;
use tokio::sync::Semaphore;

use crate::file_ops::trait_::DiceFileOps;
use crate::file_ops::trait_::FileOps;
use crate::find_buildfile::find_buildfile;
use crate::package_listing::dice::DicePackageListingResolver;
use crate::package_listing::listing::PackageListing;

type ListingLookup<'a> =
    dyn Fn(PackageLabel) -> BoxFuture<'a, buck2_error::Result<PackageListing>> + Send + Sync + 'a;

#[derive(Default)]
struct PackageCoverage {
    subpackages: OnceLock<BuckMutSet<CellPath>>,
}

impl PackageCoverage {
    fn covers(&self, path: CellPath) -> bool {
        self.subpackages
            .get()
            .is_some_and(|subpackages| !subpackages.contains(&path))
    }
}

/// Resolves a list of CellPath to a stream of Package representing all the
/// packages recursively contained in the paths (used for resolving patterns
/// like `//module/...`). There's no guarantees about the order that results
/// are returned, if ordering is important the caller needs to handle it.
pub fn find_package_roots_stream(
    ctx: &DiceTransaction,
    paths: Vec<CellPath>,
) -> impl Stream<Item = buck2_error::Result<PackageLabel>> + '_ {
    // Ideally we wouldn't take a Transaction here, but if we pull things like the package_listing_resolver
    // out of the ctx, that resolver would have a lifetime bound to the ctx and then we couldn't
    // do a tokio::spawn. So, we need to only pull those things out within the spawned task.
    // This will likely need to be changed to be another trait so we can write some tests.

    // TODO(cjhopman): Convert this to a inline defined stream when support for those is good.
    let (packages_tx, packages_rx) = mpsc::unbounded();

    // We don't wait on the task finishing. The packages_rx we return will naturally end when the tx side is dropped.
    let ctx_data = ctx.per_transaction_data();
    let ctx = ctx.dupe();
    let spawned = spawn_dropcancel(
        |_cancellations| {
            async move {
                // ignore because the errors will be sent back via the stream
                let _ignored = ctx
                    .ctx()
                    .with_linear_recompute(|ctx| {
                        async move {
                            collect_package_roots(&DiceFileOps(ctx), paths, |res| {
                                packages_tx.unbounded_send(res)
                            })
                            .await
                        }
                        .boxed()
                    })
                    .await;

                buck2_error::Ok(())
            }
            .boxed()
        },
        &*ctx_data.spawner,
        ctx_data,
    );

    DropTogether::new(packages_rx, spawned)
}

pub async fn collect_package_roots<E>(
    file_ops: &dyn FileOps,
    paths: Vec<CellPath>,
    collector: impl FnMut(buck2_error::Result<PackageLabel>) -> Result<(), E>,
) -> Result<(), E> {
    collect_package_roots_impl(file_ops, paths, collector, None).await
}

/// The collector starts loading each package before its listing is requested.
pub async fn collect_package_roots_with_listing<E>(
    ctx: LinearRecomputeDiceComputations<'_, '_>,
    paths: Vec<CellPath>,
    collector: impl FnMut(buck2_error::Result<PackageLabel>) -> Result<(), E>,
) -> Result<(), E> {
    let file_ops = DiceFileOps(ctx);
    let ctx = &file_ops.0;
    let lookup = move |package| {
        async move {
            let mut ctx = ctx.get();
            DicePackageListingResolver(&mut ctx)
                .resolve_package_listing(package)
                .await
        }
        .boxed()
    };
    collect_package_roots_impl(&file_ops, paths, collector, Some(&lookup)).await
}

async fn collect_package_roots_impl<'a, E>(
    file_ops: &'a dyn FileOps,
    paths: Vec<CellPath>,
    mut collector: impl FnMut(buck2_error::Result<PackageLabel>) -> Result<(), E>,
    lookup: Option<&'a ListingLookup<'a>>,
) -> Result<(), E> {
    // While we are discovering packages we may also be trying to load them. Both of these can
    // require reading dirs so we want to leave some capacity to serve the package loading.
    // We should make sure this is less than the semaphore used for limiting total read_dir.
    // TODO(cjhopman): We could probably figure out some form of tiered semaphore and tokio
    // num threads configuration to coordinate these.
    static SEMAPHORE: LazyLock<Semaphore> = LazyLock::new(|| Semaphore::new(300));
    let semaphore = &SEMAPHORE;

    let mut queue = FuturesUnordered::new();
    let mut listings = FuturesUnordered::new();
    let mut seen = BuckMutSet::default();
    let mut buildfiles_by_cell = BuckMutMap::default();

    let list_dir = |path: CellPath, coverage: Option<Arc<PackageCoverage>>| async move {
        let covered = || {
            coverage
                .as_ref()
                .is_some_and(|coverage| coverage.covers(path))
        };
        if covered() {
            return (path, coverage, None);
        }
        let _permit = semaphore.acquire().await.unwrap();
        if covered() {
            return (path, coverage, None);
        }
        let listing = file_ops.read_dir(path).await;
        (path, coverage, Some(listing))
    };

    for path in paths {
        match file_ops.is_ignored(path).await.map(|v| v.is_ignored()) {
            Ok(true) => {
                // TODO(cjhopman): Ignoring this matches buck1 behavior, but we'd like this to be an error.
            }
            Ok(false) => {
                if seen.insert(path) {
                    queue.push(list_dir(path, None));
                }
            }
            Err(e) => collector(Err(
                e.context(format!("Error resolving recursive spec `{path}/...`"))
            ))?,
        }
    }

    while !queue.is_empty() {
        let (path, mut coverage, listing) = if listings.is_empty() {
            queue.next().await.expect("directory queue is nonempty")
        } else {
            tokio::select! {
            biased;
            Some(listing) = listings.next(), if !listings.is_empty() => {
                let (package, coverage, result): (
                    PackageLabel,
                    Arc<PackageCoverage>,
                    buck2_error::Result<PackageListing>,
                ) = listing;
                match result {
                    Ok(listing) => {
                        let root = package.as_cell_path();
                        let subpackages = coverage.subpackages.get_or_init(|| {
                            listing
                                .subpackages_within(PackageRelativePath::empty())
                                .map(|subpackage| root.join(subpackage.as_forward_rel_path()))
                                .collect::<BuckMutSet<_>>()
                        });
                        for child in subpackages {
                            if seen.insert(*child) {
                                queue.push(list_dir(*child, Some(coverage.dupe())));
                            }
                        }
                    }
                    Err(_) => {},
                }
                continue;
            }
            Some(directory) = queue.next() => directory,
            }
        };
        let Some(listing) = listing else {
            continue;
        };
        let (buildfile_candidates, listing) = {
            let r = async {
                let cell = path.cell();
                let buildfiles = match buildfiles_by_cell.entry(cell) {
                    Entry::Occupied(entry) => entry.into_mut(),
                    Entry::Vacant(entry) => entry.insert(file_ops.buildfiles(cell).await?),
                };
                buck2_error::Ok((buildfiles, listing?.included))
            }
            .await;

            match r {
                Ok(r) => r,
                Err(e) => {
                    collector(Err(
                        e.context(format!("Error resolving recursive spec `{path}/...`"))
                    ))?;
                    continue;
                }
            }
        };

        if coverage
            .as_ref()
            .is_some_and(|coverage| coverage.covers(path))
        {
            continue;
        }

        let mut directories = listing
            .iter_with_tag()
            .rev()
            .filter(|(_, file_type)| file_type.is_dir())
            .peekable();
        if find_buildfile(buildfile_candidates, &listing).is_some() {
            match PackageLabel::from_cell_path(path) {
                Ok(package) => {
                    collector(Ok(package))?;
                    if let Some(lookup) = lookup
                        && directories.peek().is_some()
                    {
                        let owned_coverage = Arc::new(PackageCoverage::default());
                        let listing_coverage = owned_coverage.dupe();
                        listings.push(
                            lookup(package).map(move |result| (package, listing_coverage, result)),
                        );
                        coverage = Some(owned_coverage);
                    }
                }
                Err(error) => {
                    collector(Err(error))?;
                    coverage = None;
                }
            }
        }

        for (file_name, _) in directories {
            let child = path.join(file_name);
            if seen.insert(child) {
                queue.push(list_dir(child, coverage.dupe()));
            }
        }
    }

    Ok(())
}

/// From a given root, this will walk the file tree and find all recursive "package
/// roots" (i.e. directories that contain build files). It will return all the
/// found roots.
pub(crate) async fn find_package_roots(
    cell_path: CellPath,
    fs: &dyn FileOps,
) -> buck2_error::Result<Vec<PackageLabel>> {
    let mut results = Vec::new();
    collect_package_roots(fs, vec![cell_path], |res| {
        results.push(res);
        buck2_error::Ok(())
    })
    .await?;
    let mut results = results.into_iter().collect::<Result<Vec<_>, _>>()?;
    results.sort();
    Ok(results)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::Arc;
    use std::sync::Mutex;
    use std::time::Duration;

    use async_trait::async_trait;
    use buck2_core::cells::name::CellName;
    use buck2_fs::paths::file_name::FileNameBuf;

    use super::*;
    use crate::file_ops::metadata::RawPathMetadata;
    use crate::file_ops::metadata::ReadDirOutput;
    use crate::file_ops::testing::TestFileOps;
    use crate::ignores::file_ignores::FileIgnoreResult;

    struct CountingFileOps {
        files: TestFileOps,
        reads: Mutex<Vec<CellPath>>,
        fail_read: Option<CellPath>,
    }

    #[async_trait]
    impl FileOps for CountingFileOps {
        async fn read_file_if_exists(&self, path: CellPath) -> buck2_error::Result<Option<String>> {
            self.files.read_file_if_exists(path).await
        }

        async fn read_dir(&self, path: CellPath) -> buck2_error::Result<ReadDirOutput> {
            self.reads.lock().unwrap().push(path);
            if self.fail_read == Some(path) {
                return Err(buck2_error::buck2_error!(
                    buck2_error::ErrorTag::Environment,
                    "Intentional directory error"
                ));
            }
            self.files.read_dir(path).await
        }

        async fn is_ignored(&self, path: CellPath) -> buck2_error::Result<FileIgnoreResult> {
            self.files.is_ignored(path).await
        }

        async fn read_path_metadata_if_exists(
            &self,
            path: CellPath,
        ) -> buck2_error::Result<Option<RawPathMetadata>> {
            self.files.read_path_metadata_if_exists(path).await
        }

        async fn buildfiles<'a>(&self, cell: CellName) -> buck2_error::Result<Arc<[FileNameBuf]>> {
            self.files.buildfiles(cell).await
        }
    }

    fn single_cell_ops(files: &[&str]) -> CountingFileOps {
        CountingFileOps {
            files: TestFileOps::new_with_files(BTreeMap::from_iter(
                files
                    .iter()
                    .map(|path| (CellPath::testing_new(path), String::new())),
            )),
            reads: Mutex::new(Vec::new()),
            fail_read: None,
        }
    }

    fn listing_with_subpackages(paths: &[&str]) -> PackageListing {
        PackageListing::new(
            Vec::new(),
            Vec::new(),
            paths
                .iter()
                .map(|path| PackageRelativePath::new(path).unwrap().to_owned())
                .collect(),
            FileNameBuf::unchecked_new("BUCK"),
        )
    }

    #[tokio::test]
    async fn pending_listing_does_not_block_child_loading() -> buck2_error::Result<()> {
        let ops = single_cell_ops(&["root//pkg/BUCK", "root//pkg/plain/child/BUCK"]);
        let lookup = |_: PackageLabel| -> BoxFuture<'_, buck2_error::Result<PackageListing>> {
            futures::future::pending().boxed()
        };
        let mut packages = BuckMutSet::default();
        tokio::time::timeout(
            Duration::from_secs(2),
            collect_package_roots_impl(
                &ops,
                vec![CellPath::testing_new("root//pkg")],
                |package| {
                    assert!(packages.insert(package?));
                    buck2_error::Ok(())
                },
                Some(&lookup),
            ),
        )
        .await
        .expect("pending listing must not delay raw discovery")?;
        assert_eq!(packages.len(), 2);
        Ok(())
    }

    #[tokio::test]
    async fn ready_listing_skips_only_its_non_package_frontier() -> buck2_error::Result<()> {
        let ops = single_cell_ops(&[
            "root//pkg/BUCK",
            "root//pkg/plain/source",
            "root//pkg/child/BUCK",
            "root//pkg/child/grandchild/BUCK",
        ]);
        for overlap in [false, true] {
            ops.reads.lock().unwrap().clear();
            let lookup =
                |package: PackageLabel| -> BoxFuture<'_, buck2_error::Result<PackageListing>> {
                    let listing = match package.as_cell_path().path().as_str() {
                        "pkg" => listing_with_subpackages(&["child"]),
                        "pkg/child" => listing_with_subpackages(&["grandchild"]),
                        _ => panic!("leaf packages must not request listings"),
                    };
                    futures::future::ready(Ok(listing)).boxed()
                };
            let mut packages = BuckMutSet::default();
            let mut paths = vec![CellPath::testing_new("root//pkg")];
            if overlap {
                paths.push(CellPath::testing_new("root//pkg/child"));
            }
            collect_package_roots_impl(
                &ops,
                paths,
                |package| {
                    assert!(packages.insert(package?));
                    buck2_error::Ok(())
                },
                Some(&lookup),
            )
            .await?;
            assert_eq!(packages.len(), 3);
            assert!(
                !ops.reads
                    .lock()
                    .unwrap()
                    .contains(&CellPath::testing_new("root//pkg/plain"))
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn listing_error_preserves_raw_errors_and_healthy_descendants() -> buck2_error::Result<()>
    {
        let mut ops = single_cell_ops(&[
            "root//pkg/BUCK",
            "root//pkg/broken/source",
            "root//pkg/healthy/BUCK",
        ]);
        ops.fail_read = Some(CellPath::testing_new("root//pkg/broken"));
        let lookup = |_: PackageLabel| -> BoxFuture<'_, buck2_error::Result<PackageListing>> {
            futures::future::ready(Err(buck2_error::buck2_error!(
                buck2_error::ErrorTag::Environment,
                "Listing unavailable"
            )))
            .boxed()
        };
        let mut packages = BuckMutSet::default();
        let mut errors = Vec::new();
        collect_package_roots_impl(
            &ops,
            vec![CellPath::testing_new("root//pkg")],
            |result| {
                match result {
                    Ok(package) => {
                        assert!(packages.insert(package));
                    }
                    Err(error) => errors.push(format!("{error:#}")),
                }
                buck2_error::Ok(())
            },
            Some(&lookup),
        )
        .await?;
        assert_eq!(packages.len(), 2);
        assert_eq!(errors.len(), 1);
        assert!(errors[0].contains("root//pkg/broken/..."));
        assert!(errors[0].contains("Intentional directory error"));
        Ok(())
    }
}

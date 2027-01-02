/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::Path;
use std::path::PathBuf;

use anyhow::Context;
use buck2_e2e::lsp::file_uri;
use buck2_e2e::prelude::*;

fn git(args: &[&str], cwd: &Path) -> anyhow::Result<String> {
    let output = std::process::Command::new("git")
        .args(args)
        .current_dir(cwd)
        .output()
        .context("Running git")?;
    anyhow::ensure!(
        output.status.success(),
        "`git {}` failed ({}):\n{}",
        args.join(" "),
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(String::from_utf8(output.stdout)?.trim().to_owned())
}

/// Create a repository to fetch from.
///
/// It sits next to the project rather than inside it, so that buck neither sees it as
/// source nor watches it.
fn create_repo(cwd: &Path, name: &str) -> anyhow::Result<PathBuf> {
    let repo = std::path::absolute(cwd.parent().context("The project has a parent")?.join(name))?;
    fs::create_dir(&repo)?;
    git(&["init"], &repo)?;
    git(&["config", "user.name", "notarealuser"], &repo)?;
    git(&["config", "user.email", "notarealuser@fb.com"], &repo)?;
    // git_fetch asks for a commit by hash, which a repository only serves when told to.
    // The hosts it is aimed at allow that; a freshly created repository does not.
    git(&["config", "uploadpack.allowAnySHA1InWant", "true"], &repo)?;

    fs::write(repo.join("hello.txt"), "hello\n")?;
    fs::create_dir(repo.join("subdir"))?;
    fs::write(repo.join("subdir").join("nested.txt"), "nested\n")?;
    git(&["add", "."], &repo)?;
    git(&["commit", "-m", "Commit name"], &repo)?;
    Ok(repo)
}

/// Make the test's targets fetch the last commit of `repo`, and return that commit.
fn pin_repo(cwd: &Path, repo: &Path) -> anyhow::Result<String> {
    let rev = git(&["log", "--format=format:%H", "-1"], repo)?;

    let mut buckconfig = fs::OpenOptions::new()
        .append(true)
        .open(cwd.join(".buckconfig"))?;
    write!(
        buckconfig,
        "\n[test_git_fetch]\n  repo = {}\n  rev = {rev}\n",
        file_uri(repo)
    )?;
    Ok(rev)
}

fn init_repo(cwd: &Path) -> anyhow::Result<String> {
    pin_repo(cwd, &create_repo(cwd, "remote")?)
}

async fn fetched(buck: &Buck, target: &str) -> anyhow::Result<PathBuf> {
    let res = buck
        .build_without_report(&[target, "--show-full-simple-output"])
        .await?;
    Ok(PathBuf::from(res.stdout.trim()))
}

#[buck_test(inplace = false)]
async fn test_fetches_the_work_tree(buck: &Buck) -> anyhow::Result<()> {
    init_repo(buck.cwd())?;

    let out = fetched(buck, "root//:fetch.git").await?;
    assert_eq!(fs::read_to_string(out.join("hello.txt"))?, "hello\n");
    Ok(())
}

#[buck_test(inplace = false)]
async fn test_requested_paths_are_sub_targets(buck: &Buck) -> anyhow::Result<()> {
    init_repo(buck.cwd())?;

    let out = fetched(buck, "root//:fetch.git[subdir]").await?;
    assert_eq!(fs::read_to_string(out.join("nested.txt"))?, "nested\n");
    Ok(())
}

#[buck_test(inplace = false)]
async fn test_git_dir_sub_target_is_a_repository(buck: &Buck) -> anyhow::Result<()> {
    let rev = init_repo(buck.cwd())?;

    let git_dir = fetched(buck, "root//:fetch.git[.git]").await?;

    // Validate this is a proper .git tree
    assert_eq!(
        git(
            &[
                "--git-dir",
                &git_dir.to_string_lossy(),
                "cat-file",
                "-t",
                &rev
            ],
            buck.cwd()
        )?,
        "commit"
    );
    Ok(())
}

#[buck_test(inplace = false)]
async fn test_git_dir_has_no_template_files(buck: &Buck) -> anyhow::Result<()> {
    init_repo(buck.cwd())?;

    let git_dir = fetched(buck, "root//:fetch.git[.git]").await?;

    // git's own template installs sample hooks, and a user's can install real ones, which
    // would then run during the fetch.
    assert!(!git_dir.join("hooks").exists());
    Ok(())
}

#[buck_test(inplace = false)]
async fn test_hooks_path_hooks_do_not_run(buck: &Buck) -> anyhow::Result<()> {
    init_repo(buck.cwd())?;

    // A user's config can also name a directory of hooks for every repository.
    let user = std::path::absolute(
        buck.cwd()
            .parent()
            .context("The project has a parent")?
            .join("user"),
    )?;
    let hooks = user.join("hooks");
    fs::create_dir_all(&hooks)?;
    // The first runs as soon as the repository is created, the second at the end.
    for hook in ["reference-transaction", "post-checkout"] {
        let path = hooks.join(hook);
        fs::write(&path, "#!/bin/sh\n: > \"$(dirname \"$0\")/ran\"\n")?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755))?;
        }
    }
    let gitconfig = user.join("gitconfig");
    git(
        &[
            "config",
            "--file",
            &gitconfig.to_string_lossy(),
            "core.hooksPath",
            &hooks.to_string_lossy(),
        ],
        buck.cwd(),
    )?;

    buck.build(&["root//:fetch.git"])
        .env("GIT_CONFIG_GLOBAL", &gitconfig)
        .await?;

    assert!(!hooks.join("ran").exists());
    Ok(())
}

/// The contents of all files below `dir`, by their path in it.
fn read_files(dir: &Path) -> anyhow::Result<BTreeMap<PathBuf, Vec<u8>>> {
    let mut files = BTreeMap::new();
    let mut dirs = vec![dir.to_owned()];
    while let Some(next) = dirs.pop() {
        for entry in fs::read_dir(next)? {
            let entry = entry?;
            let path = entry.path();
            if entry.file_type()?.is_dir() {
                dirs.push(path);
            } else {
                files.insert(path.strip_prefix(dir)?.to_owned(), fs::read(&path)?);
            }
        }
    }
    Ok(files)
}

#[buck_test(inplace = false)]
async fn test_git_dir_is_reproducible(buck: &mut Buck) -> anyhow::Result<()> {
    let submodule = create_repo(buck.cwd(), "submodule")?;
    let repo = create_repo(buck.cwd(), "remote")?;
    git(
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            &file_uri(&submodule),
            "submodule",
        ],
        &repo,
    )?;
    git(&["commit", "-m", "Add submodule"], &repo)?;
    pin_repo(buck.cwd(), &repo)?;

    let gitconfig = repo.with_file_name("gitconfig");
    // By default, git doesn't clone submodules from local repositories, and it unpacks small
    // fetches instead of keeping the pack that the remote sent.
    fs::write(
        &gitconfig,
        "[protocol \"file\"]\n  allow = always\n[transfer]\n  unpackLimit = 1\n",
    )?;
    buck.set_env("GIT_CONFIG_GLOBAL", &gitconfig);

    let first = fetched(buck, "root//:submodules.git[.git]").await?;

    // The branch of the submodule's remote moves on, and both remotes send the same objects in
    // a different pack.
    git(&["commit", "--allow-empty", "-m", "Next"], &submodule)?;
    for remote in [&repo, &submodule] {
        git(&["-c", "pack.compression=0", "repack", "-adF"], remote)?;
    }

    let second = fetched(buck, "root//elsewhere:submodules.git[.git]").await?;

    let first = read_files(&first)?;
    let second = read_files(&second)?;
    assert!(first.contains_key(Path::new("modules/submodule/HEAD")));
    assert_eq!(
        first.keys().collect::<Vec<_>>(),
        second.keys().collect::<Vec<_>>()
    );
    for (path, contents) in &first {
        assert!(contents == &second[path], "`{}` differs", path.display());
    }
    Ok(())
}

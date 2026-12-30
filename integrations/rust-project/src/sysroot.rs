/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::process::Stdio;

#[cfg(not(fbcode_build))]
use anyhow::Context;
use rustc_hash::FxHashMap;
use tracing::instrument;

use crate::buck::Buck;
use crate::buck::to_project_json;
use crate::buck::truncate_line_ending;
use crate::buck::utf8_output;
use crate::cli::develop_with_sysroot;
use crate::project_json::Crate;
use crate::project_json::Sysroot;
use crate::target::AliasedTargetInfo;
use crate::target::ExpandedAndResolved;
use crate::target::Target;

#[derive(Debug)]
pub(crate) enum SysrootConfig {
    Sysroot(PathBuf),
    BuckConfig,
    Rustup,
}

/// Where a project's sysroot comes from.
pub(crate) enum SysrootSource {
    /// `--sysroot` or rustup.
    Configured(Sysroot),
    /// The buckconfig, with the rustc and proc macro server of the targets' toolchain when it has
    /// them.
    BuckConfig(Sysroot),
    /// The standard library the toolchain adds as explicit deps, with the rustc and proc macro
    /// server of the targets' toolchain, or of this sysroot when it has none.
    Deps(PathBuf),
}

impl SysrootSource {
    pub(crate) fn resolve(
        self,
        buck: &Buck,
        expanded_and_resolved: &ExpandedAndResolved,
        aliases: &FxHashMap<Target, AliasedTargetInfo>,
    ) -> Result<Sysroot, anyhow::Error> {
        let toolchain_root = expanded_and_resolved.sysroot.root.clone();
        match self {
            SysrootSource::Configured(sysroot) => Ok(sysroot),
            SysrootSource::BuckConfig(sysroot) => Ok(Sysroot {
                sysroot: toolchain_root.unwrap_or(sysroot.sysroot),
                ..sysroot
            }),
            SysrootSource::Deps(sysroot) => standard_library_sysroot(
                buck,
                toolchain_root.unwrap_or(sysroot),
                expanded_and_resolved,
                aliases,
            ),
        }
    }
}

/// Requested targets become rust-analyzer workspace members.
#[derive(Debug, PartialEq)]
pub(crate) struct RequestedWorkspaceTargets {
    /// Members of `sysroot_project`; the rest of the standard library is loaded as non-members.
    pub(crate) sysroot: Vec<Target>,
    /// Members of `crates`.
    pub(crate) project: Vec<Target>,
}

impl RequestedWorkspaceTargets {
    /// Split `targets` by whether they are in the buckified standard library at `sysroot_src`.
    pub(crate) fn new(targets: Vec<Target>, sysroot_src: Option<&Path>) -> Self {
        let Some(sysroot_src) = sysroot_src else {
            return RequestedWorkspaceTargets {
                sysroot: vec![],
                project: targets,
            };
        };

        let package = sysroot_package(sysroot_src);
        let (sysroot, project) = targets
            .into_iter()
            .partition(|target| is_in_package_tree(target, &package));
        RequestedWorkspaceTargets { sysroot, project }
    }
}

/// Choose sysroot and sysroot_src based on platform.
///
/// `sysroot` is the directory that contains std crates:
/// <https://doc.rust-lang.org/rustc/command-line-arguments.html#--sysroot-override-the-system-root>
/// and also contains libexec helpers such as rust-analyzer-proc-macro-srv.
///
/// `sysroot_src` is the directory that contains the source to std crates:
/// <https://rust-analyzer.github.io/manual.html#non-cargo-based-projects>
///
/// `sysroot_project` contains the standard library targets visible from
/// `requested`, and those in `requested.sysroot` are workspace members.
#[instrument(skip_all)]
pub(crate) fn resolve_buckconfig_sysroot(
    buck: &Buck,
    project_root: &Path,
    sysroot_src: Option<PathBuf>,
    requested: &RequestedWorkspaceTargets,
) -> Result<Sysroot, anyhow::Error> {
    #[cfg(fbcode_build)]
    let sysroot = project_root.join("third-party/rust-toolchain/rustup/current/basic");
    #[cfg(not(fbcode_build))]
    let sysroot: PathBuf = {
        let mut sysroot_cmd = Command::new("rustc");
        sysroot_cmd
            .arg("--print=sysroot")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let sysroot_child = sysroot_cmd.spawn()?;

        let mut sysroot = utf8_output(sysroot_child.wait_with_output(), &sysroot_cmd)
            .context("error asking rustc for sysroot")?;
        truncate_line_ending(&mut sysroot);
        sysroot.into()
    };

    let (sysroot_src, sysroot_project) = match sysroot_src {
        Some(sysroot_src) => {
            let universe_targets = [requested.sysroot.as_slice(), &requested.project].concat();
            let mut sysroot_targets = buck.query_sysroot_targets(
                &format!("{}:", sysroot_package(&sysroot_src)),
                &universe_targets,
            );
            sysroot_targets.extend(requested.sysroot.iter().cloned());

            // the `library` path component needs to be appended to the `sysroot_src_path`
            // so that rust-analyzer will be able to find standard library sources.
            let sysroot_src = project_root.join(sysroot_src).join("library");

            let mut sysroot_project = develop_with_sysroot(
                buck,
                sysroot_targets,
                SysrootSource::Configured(Sysroot {
                    sysroot: sysroot.clone(),
                    sysroot_src: Some(sysroot_src.clone()),
                    sysroot_project: None,
                }),
                true,
                false,
                false,
                &[], // sysroot doesn't get any extra cfgs
                &[],
                None,
            )?;
            strip_lang_crate_versions(&mut sysroot_project.crates);

            (Some(sysroot_src), Some(sysroot_project))
        }
        None => (None, None),
    };

    Ok(Sysroot {
        sysroot,
        sysroot_src,
        sysroot_project,
    })
}

fn sysroot_package(sysroot_src: &Path) -> String {
    format!("fbsource//{}", sysroot_src.to_string_lossy())
}

/// Is `target` in `package` or one of its subpackages?
fn is_in_package_tree(target: &Target, package: &str) -> bool {
    target
        .strip_prefix(package)
        .is_some_and(|rest| rest.starts_with(':') || rest.starts_with('/'))
}

/// The sysroot made of the standard library that `expanded_and_resolved` depends on, with the
/// rustc and proc macro server in `sysroot`.
pub(crate) fn standard_library_sysroot(
    buck: &Buck,
    sysroot: PathBuf,
    expanded_and_resolved: &ExpandedAndResolved,
    aliases: &FxHashMap<Target, AliasedTargetInfo>,
) -> Result<Sysroot, anyhow::Error> {
    let Some(standard_library) = &expanded_and_resolved.sysroot.standard_library else {
        return Ok(Sysroot {
            sysroot,
            sysroot_src: None,
            sysroot_project: None,
        });
    };

    let mut sysroot = Sysroot {
        sysroot,
        sysroot_src: Some(standard_library.src.clone()),
        sysroot_project: None,
    };
    let standard_library = ExpandedAndResolved {
        queried_proc_macros: expanded_and_resolved.queried_proc_macros.clone(),
        resolved_deps: standard_library.resolved_deps.clone(),
        ..Default::default()
    };
    let mut project = to_project_json(
        sysroot.clone(),
        standard_library,
        aliases.clone(),
        false,
        false,
        &[],
        &[],
        buck,
        None,
    )?;
    strip_lang_crate_versions(&mut project.crates);
    sysroot.sysroot_project = Some(project);
    Ok(sysroot)
}

/// rust-analyzer identifies lang crates by name, so `core-0.0.0` needs to be `core`.
fn strip_lang_crate_versions(crates: &mut [Crate]) {
    for krate in crates {
        if let Some(display_name) = &mut krate.display_name {
            *display_name = display_name
                .strip_suffix("-0.0.0")
                .unwrap_or(display_name)
                .to_owned();
        }
    }
}

#[instrument(ret)]
pub(crate) fn resolve_rustup_sysroot() -> Result<Sysroot, anyhow::Error> {
    let mut cmd = Command::new("rustc");
    cmd.arg("--print=sysroot")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut output = utf8_output(cmd.output(), &cmd)?;
    truncate_line_ending(&mut output);
    let sysroot = PathBuf::from(output);
    let sysroot_src = sysroot
        .join("lib")
        .join("rustlib")
        .join("src")
        .join("rust")
        .join("library");

    let sysroot = Sysroot {
        sysroot,
        sysroot_src: Some(sysroot_src),
        sysroot_project: None, // rustup sysroot is not buckified
    };
    Ok(sysroot)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::target::SysrootInfo;

    fn resolve(source: SysrootSource, toolchain_root: Option<&str>) -> Sysroot {
        let expanded_and_resolved = ExpandedAndResolved {
            sysroot: SysrootInfo {
                root: toolchain_root.map(PathBuf::from),
                standard_library: None,
            },
            ..Default::default()
        };
        let buck = Buck::new(None, None, None, None);
        source
            .resolve(&buck, &expanded_and_resolved, &FxHashMap::default())
            .expect("resolving a sysroot without a standard library runs no commands")
    }

    fn sysroot(path: &str) -> Sysroot {
        Sysroot {
            sysroot: PathBuf::from(path),
            sysroot_src: Some(PathBuf::from("/fbsource/library")),
            sysroot_project: None,
        }
    }

    #[test]
    fn buckconfig_sysroot_uses_the_targets_toolchain() {
        let pinned = "/fbsource/buck-out/1.99.1/rustup/basic";
        let resolved = resolve(SysrootSource::BuckConfig(sysroot("/default")), Some(pinned));
        assert_eq!(resolved, sysroot(pinned));
    }

    #[test]
    fn buckconfig_sysroot_falls_back_without_a_toolchain_root() {
        let resolved = resolve(SysrootSource::BuckConfig(sysroot("/default")), None);
        assert_eq!(resolved, sysroot("/default"));
    }

    #[test]
    fn deps_sysroot_uses_the_targets_toolchain() {
        let pinned = "/fbsource/buck-out/1.99.1/rustup/basic";
        let resolved = resolve(SysrootSource::Deps(PathBuf::from("/default")), Some(pinned));
        assert_eq!(resolved.sysroot, PathBuf::from(pinned));
    }

    #[test]
    fn configured_sysroot_ignores_the_targets_toolchain() {
        let resolved = resolve(
            SysrootSource::Configured(sysroot("/configured")),
            Some("/fbsource/buck-out/1.99.1/rustup/basic"),
        );
        assert_eq!(resolved, sysroot("/configured"));
    }

    #[test]
    fn requested_workspace_targets() {
        let sysroot_src = Path::new("third-party/rust-toolchain/1.99.1/rust");
        let targets = [
            "fbsource//third-party/rust-toolchain/1.99.1/rust:std",
            "fbsource//third-party/rust-toolchain/1.99.1/rust/library:core",
            "fbsource//third-party/rust-toolchain/1.99.1/rustup:rustup",
            "fbcode//rust_devx/rust_devx_e2e:libfoo",
        ]
        .map(Target::new)
        .to_vec();

        let requested = RequestedWorkspaceTargets::new(targets.clone(), Some(sysroot_src));

        assert_eq!(
            requested,
            RequestedWorkspaceTargets {
                sysroot: targets[..2].to_vec(),
                // `rustup` shares the path prefix, but is a sibling package.
                project: targets[2..].to_vec(),
            }
        );
    }
}

/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

//! The helper's BES settings, read from the command's project buckconfig with buck2's own
//! loader, as the in-daemon sink read them from the daemon's.
//!
//! [`load_root_config`] parses the cells and then the root cell's config through
//! `buck2_common::legacy_configs`, so file order, `<file:>`/`<?file:>` includes,
//! `.buckconfig.d`, `.buckconfig.local`, `~/.buckconfig.d`, `~/.buckconfig.local` and
//! `/etc/buckconfig.d` are the daemon's. [`config_args_from_argv`] takes the command's `-c` and
//! `--config-file` from the forwarded header's command line, which the in-daemon sink never saw:
//! it read the daemon's config, without any command's arguments. [`resolve`] reads the keys the
//! sink read, including `[bes] connection = re_client`, which borrows `[buck2_re_client]`'s
//! engine address, headers and TLS files.

use std::path::Path;
use std::path::PathBuf;
use std::time::Duration;

use buck2_cli_proto::ConfigOverride;
use buck2_cli_proto::config_override::ConfigType;
use buck2_common::legacy_configs::cells::BuckConfigBasedCells;
use buck2_common::legacy_configs::configs::LegacyBuckConfig;
use buck2_common::legacy_configs::key::BuckconfigKeyRef;
use buck2_core::fs::project::ProjectRoot;
use buck2_fs::error::IoResultExt;
use buck2_fs::paths::abs_path::AbsPath;
use buck2_re_configuration::Buck2OssReConfiguration;

use crate::bazel_converter::BesRemoteServices;
use crate::bes_client::BesChannelSettings;
use crate::bes_client::BesConfig;
use crate::bes_client::BesEventFormat;
use crate::bes_client::BesTls;
use crate::bes_client::DEFAULT_REPLAY_SPILL_MAX_BYTES;
use crate::bes_client::DEFAULT_RETRY_WINDOW_SECS;
use crate::env::expand_bes_config_env_vars_reporting;

const RE: &str = "buck2_re_client";

#[derive(Debug, Default, PartialEq)]
pub struct ConfigArgs {
    pub overrides: Vec<ConfigOverride>,
    /// One line per argument left out, saying why.
    pub not_honoured: Vec<String>,
}

/// `-c`/`--config` and `--config-file` from a command line, in order, as the client turns them
/// into `ConfigOverride`s. A `--config-file` path is absolute or relative to the client's working
/// directory, `working_dir`. A cell-prefixed `cell//…` argument is left out: the client resolves
/// the alias to a cell path with its own cell resolver before it sends the override, and the
/// header carries only the raw argument. Arguments inside `@argfile`s or `--flagfile`s are not
/// in the header, which carries the command line before their expansion.
pub fn config_args_from_argv(argv: &[String], working_dir: &Path) -> ConfigArgs {
    let mut out = ConfigArgs::default();
    let mut args = argv.iter().skip(1);
    while let Some(arg) = args.next() {
        if arg == "--" {
            break;
        }
        let (kind, value) = if arg == "-c" || arg == "--config" {
            (ConfigType::Value, args.next().cloned())
        } else if let Some(v) = arg.strip_prefix("--config=") {
            (ConfigType::Value, Some(v.to_owned()))
        } else if let Some(v) = arg
            .strip_prefix("-c")
            .filter(|v| !v.is_empty() && !arg.starts_with("--"))
        {
            (
                ConfigType::Value,
                Some(v.trim_start_matches('=').to_owned()),
            )
        } else if arg == "--config-file" {
            (ConfigType::File, args.next().cloned())
        } else if let Some(v) = arg.strip_prefix("--config-file=") {
            (ConfigType::File, Some(v.to_owned()))
        } else {
            if arg.starts_with('@') || arg == "--flagfile" || arg.starts_with("--flagfile=") {
                out.not_honoured.push(format!(
                    "{arg}: the header carries the command line before argfile expansion, so config arguments inside it are not applied"
                ));
            }
            continue;
        };
        let Some(value) = value else {
            out.not_honoured.push(format!("{arg} has no value"));
            continue;
        };
        let cell_prefixed = match kind {
            ConfigType::Value => value
                .split_once("//")
                .is_some_and(|(cell, _)| !cell.contains('=')),
            ConfigType::File => value.contains("//"),
        };
        if cell_prefixed {
            out.not_honoured.push(format!(
                "{arg} {value}: a cell-prefixed argument needs the client's cell alias resolution, which the helper does not have"
            ));
            continue;
        }
        let config_override = match kind {
            ConfigType::Value => value,
            ConfigType::File => {
                let path = Path::new(&value);
                if path.is_absolute() {
                    value
                } else {
                    working_dir.join(path).to_string_lossy().into_owned()
                }
            }
        };
        out.overrides.push(ConfigOverride {
            cell: None,
            config_override,
            config_type: kind as i32,
        });
    }
    out
}

/// The root cell's config of the project at `project_root`, with the command's overrides
/// applied, parsed as the daemon parses it.
pub async fn load_root_config(
    project_root: &Path,
    overrides: &[ConfigOverride],
) -> buck2_error::Result<LegacyBuckConfig> {
    // ProjectRoot wants the canonical path, as the daemon resolves it: a temp dir under
    // macOS's /var symlink or a Windows 8.3 short name otherwise fails its check.
    let root = buck2_fs::fs_util::canonicalize(AbsPath::new(project_root)?).categorize_input()?;
    let fs = ProjectRoot::new(root)?;
    let cells = BuckConfigBasedCells::parse_with_config_args(&fs, overrides).await?;
    let root = cells.cell_resolver.root_cell();
    cells.parse_single_cell(root, &fs).await
}

#[derive(Debug)]
pub enum Resolved {
    On {
        config: Box<BesConfig>,
        results_url: Option<String>,
    },
    /// No stream, and the one line that says why.
    Off(String),
}

/// Environment variables that win over the buckconfig when they are set and not empty. The
/// daemon starts helpers with its own environment, so these hold for every command of a daemon.
#[derive(Clone, Debug, Default)]
pub struct EnvOverrides {
    pub backend: Option<String>,
    /// `NAME=VALUE` lines, as `BUCK2_BES_HEADERS` holds them.
    pub headers: Option<String>,
    pub tls_ca_certs: Option<String>,
    pub event_format: Option<String>,
}

impl EnvOverrides {
    pub fn from_env() -> Self {
        let get = |name: &str| std::env::var(name).ok().filter(|v| !v.trim().is_empty());
        Self {
            backend: get("BUCK2_BES_BACKEND"),
            headers: get("BUCK2_BES_HEADERS"),
            tls_ca_certs: get("BUCK2_BES_TLS_CA_CERTS"),
            event_format: get("BUCK2_BES_EVENT_FORMAT"),
        }
    }
}

fn get_trimmed(config: &LegacyBuckConfig, section: &str, property: &str) -> Option<String> {
    config
        .get(BuckconfigKeyRef { section, property })
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

/// `grpcs://host` or `grpc://host` for a remote execution address, and whether that is TLS. The
/// `tls` key wins over the scheme, as it does for the remote execution client.
fn grpc_backend(address: &str, tls: Option<bool>) -> (String, bool) {
    let (scheme, host) = match address.split_once("://") {
        Some((scheme, host)) => (Some(scheme.to_ascii_lowercase()), host),
        None => (None, address),
    };
    let tls = tls.unwrap_or(!matches!(scheme.as_deref(), Some("grpc") | Some("http")));
    (
        format!(
            "{}://{}",
            if tls { "grpcs" } else { "grpc" },
            host.trim_end_matches('/')
        ),
        tls,
    )
}

/// `NAME=VALUE` entries with `$VAR` expanded, and the variables that were unset or empty.
fn parse_headers<F>(
    entries: impl IntoIterator<Item = String>,
    what: &str,
    env: &mut F,
) -> buck2_error::Result<(Vec<(String, String)>, Vec<String>)>
where
    F: FnMut(&str) -> Option<String>,
{
    let mut headers = Vec::new();
    let mut missing = Vec::new();
    for raw in entries {
        let raw = raw.trim();
        if raw.is_empty() {
            continue;
        }
        let (expanded, unset) = expand_bes_config_env_vars_reporting(raw, &mut *env);
        missing.extend(unset);
        let (key, value) = expanded.split_once('=').ok_or_else(|| {
            buck2_error::buck2_error!(
                buck2_error::ErrorTag::Input,
                "Invalid {} entry (expected `NAME=VALUE`)",
                what
            )
        })?;
        if key.trim().is_empty() {
            return Err(buck2_error::buck2_error!(
                buck2_error::ErrorTag::Input,
                "Invalid {} entry (header name is empty)",
                what
            ));
        }
        headers.push((key.trim().to_owned(), value.to_owned()));
    }
    Ok((headers, missing))
}

/// The BES settings of a command, from its root cell's config and the helper's environment.
/// `env` expands `$VAR` in headers and build metadata. Precedence, highest first: a
/// `BUCK2_BES_*` variable, then `[bes]`, then what `[bes] connection = re_client` borrows from
/// `[buck2_re_client]`.
pub fn resolve<F>(
    config: &LegacyBuckConfig,
    overrides: &EnvOverrides,
    mut env: F,
) -> buck2_error::Result<Resolved>
where
    F: FnMut(&str) -> Option<String>,
{
    let connection = get_trimmed(config, "bes", "connection");
    let re = match connection.as_deref() {
        Some("re_client") => Some(Buck2OssReConfiguration::from_legacy_config(config)?),
        None => None,
        Some(other) => {
            return Err(buck2_error::buck2_error!(
                buck2_error::ErrorTag::Input,
                "Invalid `bes.connection` `{}` (expected `re_client`)",
                other
            ));
        }
    };
    let re_tls_key: Option<bool> = config.parse(BuckconfigKeyRef {
        section: RE,
        property: "tls",
    })?;
    let borrowed = re.as_ref().and_then(|re| {
        let engine = re
            .engine_address
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())?;
        let (backend, tls) = grpc_backend(engine, re_tls_key);
        Some((backend, tls, re))
    });

    let backend = overrides
        .backend
        .clone()
        .or_else(|| get_trimmed(config, "bes", "backend"))
        .or_else(|| borrowed.as_ref().map(|(backend, _, _)| backend.clone()));
    let Some(backend) = backend else {
        return Ok(Resolved::Off(match connection.as_deref() {
            Some(_) => "BES off: [bes] connection = re_client, but [buck2_re_client] has no engine_address, and no [bes] backend or BUCK2_BES_BACKEND is set".to_owned(),
            None => "BES off: no [bes] backend, [bes] connection or BUCK2_BES_BACKEND is set".to_owned(),
        }));
    };

    // Headers: the variable, else `[bes] header`, else the RE client's `http_headers`, which
    // the RE client expands itself, so they hold `$VAR` references that are expanded here.
    let (headers, missing) = if let Some(lines) = &overrides.headers {
        parse_headers(
            lines.lines().map(str::to_owned),
            "BUCK2_BES_HEADERS",
            &mut env,
        )?
    } else {
        let listed = config
            .parse_list::<String>(BuckconfigKeyRef {
                section: "bes",
                property: "header",
            })?
            .unwrap_or_default();
        if !listed.is_empty() {
            parse_headers(listed, "`bes.header`", &mut env)?
        } else if let Some((_, _, re)) = &borrowed {
            parse_headers(
                re.http_headers
                    .iter()
                    .map(|h| format!("{}={}", h.key, h.value)),
                "`buck2_re_client.http_headers`",
                &mut env,
            )?
        } else {
            (Vec::new(), Vec::new())
        }
    };
    if !missing.is_empty() {
        let names = missing
            .iter()
            .map(|name| format!("${name}"))
            .collect::<Vec<_>>()
            .join(", ");
        return Ok(Resolved::Off(format!(
            "BES off: the headers name {names}, which the helper's environment (the daemon's) does not set, so its value would be sent empty"
        )));
    }

    let bes_tls = match (&overrides.tls_ca_certs, &borrowed) {
        (Some(ca), _) => BesTls {
            ca_certs: Some(ca.clone()),
            client_cert: borrowed
                .as_ref()
                .filter(|(_, tls, _)| *tls)
                .and_then(|(_, _, re)| re.tls_client_cert.clone()),
        },
        (None, Some((_, tls, re))) if *tls => BesTls {
            ca_certs: re.tls_ca_certs.clone(),
            client_cert: re.tls_client_cert.clone(),
        },
        _ => BesTls::default(),
    };

    let event_format = match &overrides.event_format {
        Some(v) => v.trim().parse::<BesEventFormat>()?,
        None => config
            .parse::<BesEventFormat>(BuckconfigKeyRef {
                section: "bes",
                property: "event_format",
            })?
            .unwrap_or_default(),
    };

    let mut build_metadata = Vec::new();
    for raw in config
        .parse_list::<String>(BuckconfigKeyRef {
            section: "bes",
            property: "build_metadata",
        })?
        .unwrap_or_default()
    {
        let (expanded, _) = expand_bes_config_env_vars_reporting(&raw, &mut env);
        let (key, value) = expanded.split_once('=').ok_or_else(|| {
            buck2_error::buck2_error!(
                buck2_error::ErrorTag::Input,
                "Invalid bes.build_metadata entry '{}' (expected KEY=VALUE)",
                raw
            )
        })?;
        if key.trim().is_empty() {
            return Err(buck2_error::buck2_error!(
                buck2_error::ErrorTag::Input,
                "Invalid bes.build_metadata entry '{}' (metadata key is empty)",
                raw
            ));
        }
        build_metadata.push((key.trim().to_owned(), value.to_owned()));
    }

    let set = |property: &str| get_trimmed(config, RE, property).is_some();
    let shared = set("address");
    let remote_services = BesRemoteServices {
        remote_cache: shared || set("action_cache_address") || set("cas_address"),
        remote_executor: shared || set("engine_address"),
    };
    let re_client_cas_address = get_trimmed(config, RE, "cas_address")
        .or_else(|| get_trimmed(config, RE, "address"))
        .map(|address| grpc_backend(&address, re_tls_key).0);

    let defaults = BesConfig::default();
    let bes = BesConfig {
        buffer_size: config
            .parse(BuckconfigKeyRef {
                section: "bes",
                property: "buffer_size",
            })?
            .unwrap_or(defaults.buffer_size),
        retry_backoff: config
            .parse::<u64>(BuckconfigKeyRef {
                section: "bes",
                property: "retry_backoff_duration_ms",
            })?
            .map(Duration::from_millis)
            .unwrap_or(defaults.retry_backoff),
        retry_attempts: config
            .parse(BuckconfigKeyRef {
                section: "bes",
                property: "retry_attempts",
            })?
            .unwrap_or(defaults.retry_attempts),
        retry_window: Duration::from_secs(
            config
                .parse(BuckconfigKeyRef {
                    section: "bes",
                    property: "retry_window_secs",
                })?
                .unwrap_or(DEFAULT_RETRY_WINDOW_SECS),
        ),
        replay_spill_dir: None,
        replay_spill_max_bytes: config
            .parse(BuckconfigKeyRef {
                section: "bes",
                property: "replay_spill_max_bytes",
            })?
            .unwrap_or(DEFAULT_REPLAY_SPILL_MAX_BYTES),
        message_batch_size: config.parse(BuckconfigKeyRef {
            section: "bes",
            property: "message_batch_size",
        })?,
        bes_backend: Some(backend),
        bes_headers: headers,
        bes_tls,
        build_metadata,
        event_format,
        // The artifact uploader could dial `re_client_cas_address` with these headers and TLS
        // files, but uploads stay off until they are tested against a CAS; see DESIGN-2.md.
        bazel_artifact_upload: false,
        upload_successful_action_events: config
            .parse(BuckconfigKeyRef {
                section: "bes",
                property: "upload_successful_action_events",
            })?
            .unwrap_or(true),
        bazel_artifact_upload_backend: get_trimmed(config, "bes", "bazel_artifact_upload_backend"),
        re_client_cas_address,
        bazel_artifact_upload_instance_name: get_trimmed(
            config,
            "bes",
            "bazel_artifact_upload_instance_name",
        ),
        re_client_instance_name: get_trimmed(config, RE, "instance_name"),
        bazel_artifact_uri_authority: get_trimmed(config, "bes", "bazel_artifact_uri_authority"),
        bazel_artifact_upload_max_bytes: config
            .parse(BuckconfigKeyRef {
                section: "bes",
                property: "bazel_artifact_upload_max_bytes",
            })?
            .unwrap_or(defaults.bazel_artifact_upload_max_bytes),
        channel: BesChannelSettings {
            grpc_keepalive_time_secs: config.parse(BuckconfigKeyRef {
                section: RE,
                property: "grpc_keepalive_time_secs",
            })?,
            grpc_keepalive_timeout_secs: config.parse(BuckconfigKeyRef {
                section: RE,
                property: "grpc_keepalive_timeout_secs",
            })?,
            grpc_keepalive_while_idle: config.parse(BuckconfigKeyRef {
                section: RE,
                property: "grpc_keepalive_while_idle",
            })?,
            tcp_keepalive_secs: config.parse(BuckconfigKeyRef {
                section: RE,
                property: "tcp_keepalive_secs",
            })?,
            bytestream_progress_timeout_secs: config.parse(BuckconfigKeyRef {
                section: RE,
                property: "bytestream_progress_timeout_secs",
            })?,
        },
        remote_services,
        ..defaults
    };
    Ok(Resolved::On {
        config: Box::new(bes),
        results_url: get_trimmed(config, "bes", "results_url"),
    })
}

/// The project root: the helper's working directory, which is the project root the daemon
/// starts it in. The header's `working_dir` is the client's, which may be below it.
pub fn project_root() -> std::io::Result<PathBuf> {
    std::env::current_dir()
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    fn env_none(_: &str) -> Option<String> {
        None
    }

    fn write(root: &Path, rel: &str, body: &str) {
        let path = root.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, body).unwrap();
    }

    fn project() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        write(
            dir.path(),
            ".buckconfig",
            "[cells]\n  root = .\n\n[bes]\n  backend = grpc://from-buckconfig:1\n  event_format = buck\n<file:bes/extra.bcfg>\n",
        );
        write(
            dir.path(),
            "bes/extra.bcfg",
            "[bes]\n  build_metadata = ROLE=from-include\n",
        );
        dir
    }

    fn on(resolved: Resolved) -> (BesConfig, Option<String>) {
        match resolved {
            Resolved::On {
                config,
                results_url,
            } => (*config, results_url),
            Resolved::Off(reason) => panic!("expected a stream, got: {reason}"),
        }
    }

    async fn load(root: &Path, argv: &[&str]) -> LegacyBuckConfig {
        let argv: Vec<String> = argv.iter().map(|s| (*s).to_owned()).collect();
        let args = config_args_from_argv(&argv, root);
        load_root_config(root, &args.overrides).await.unwrap()
    }

    #[tokio::test]
    async fn reads_bes_through_includes() {
        let dir = project();
        let config = load(dir.path(), &["buck2", "build"]).await;
        let (bes, _) = on(resolve(&config, &EnvOverrides::default(), env_none).unwrap());
        assert_eq!(bes.bes_backend.as_deref(), Some("grpc://from-buckconfig:1"));
        assert_eq!(bes.event_format, BesEventFormat::Buck);
        assert_eq!(
            bes.build_metadata,
            vec![("ROLE".to_owned(), "from-include".to_owned())]
        );
    }

    #[tokio::test]
    async fn layers_follow_the_daemons_order() {
        let dir = project();
        write(
            dir.path(),
            ".buckconfig.d/50-bes",
            "[bes]\n  backend = grpc://from-buckconfig-d:2\n  results_url = https://d/\n",
        );
        // .buckconfig.d is read before .buckconfig, so .buckconfig's backend still wins.
        let config = load(dir.path(), &["buck2", "build"]).await;
        let (bes, url) = on(resolve(&config, &EnvOverrides::default(), env_none).unwrap());
        assert_eq!(bes.bes_backend.as_deref(), Some("grpc://from-buckconfig:1"));
        assert_eq!(url.as_deref(), Some("https://d/"));

        write(
            dir.path(),
            ".buckconfig.local",
            "[bes]\n  backend = grpc://from-local:3\n",
        );
        let config = load(dir.path(), &["buck2", "build"]).await;
        let (bes, _) = on(resolve(&config, &EnvOverrides::default(), env_none).unwrap());
        assert_eq!(bes.bes_backend.as_deref(), Some("grpc://from-local:3"));

        write(
            dir.path(),
            "sub/extra.bcfg",
            "[bes]\n  backend = grpc://from-config-file:4\n",
        );
        let config = load(
            dir.path(),
            &["buck2", "build", "--config-file", "sub/extra.bcfg", "//:x"],
        )
        .await;
        let (bes, _) = on(resolve(&config, &EnvOverrides::default(), env_none).unwrap());
        assert_eq!(
            bes.bes_backend.as_deref(),
            Some("grpc://from-config-file:4")
        );

        // A later -c wins over an earlier --config-file, as the client orders them.
        let config = load(
            dir.path(),
            &[
                "buck2",
                "build",
                "--config-file=sub/extra.bcfg",
                "-c",
                "bes.backend=grpc://from-c:5",
            ],
        )
        .await;
        let (bes, _) = on(resolve(&config, &EnvOverrides::default(), env_none).unwrap());
        assert_eq!(bes.bes_backend.as_deref(), Some("grpc://from-c:5"));

        let overrides = EnvOverrides {
            backend: Some("grpc://from-env:6".to_owned()),
            ..EnvOverrides::default()
        };
        let (bes, _) = on(resolve(&config, &overrides, env_none).unwrap());
        assert_eq!(bes.bes_backend.as_deref(), Some("grpc://from-env:6"));
    }

    #[tokio::test]
    async fn re_client_connection_borrows_endpoint_headers_and_tls() {
        let dir = tempfile::tempdir().unwrap();
        write(
            dir.path(),
            ".buckconfig",
            "[cells]\n  root = .\n\n[bes]\n  connection = re_client\n\n[buck2_re_client]\n  engine_address = grpc://re.example:443\n  cas_address = grpc://re.example:443\n  tls = true\n  tls_ca_certs = ca.pem\n  http_headers = x-api-key:$TEST_KEY\n",
        );
        let config = load(dir.path(), &["buck2", "build"]).await;
        let env = |name: &str| (name == "TEST_KEY").then(|| "k".to_owned());
        let (bes, _) = on(resolve(&config, &EnvOverrides::default(), env).unwrap());
        assert_eq!(bes.bes_backend.as_deref(), Some("grpcs://re.example:443"));
        assert_eq!(
            bes.bes_headers,
            vec![("x-api-key".to_owned(), "k".to_owned())]
        );
        assert_eq!(bes.bes_tls.ca_certs.as_deref(), Some("ca.pem"));
        assert_eq!(
            bes.re_client_cas_address.as_deref(),
            Some("grpcs://re.example:443")
        );
        assert!(bes.remote_services.remote_cache && bes.remote_services.remote_executor);
        assert!(!bes.bazel_artifact_upload);

        match resolve(&config, &EnvOverrides::default(), env_none).unwrap() {
            Resolved::Off(reason) => {
                assert!(reason.contains("$TEST_KEY"), "{reason}");
                assert_eq!(reason.lines().count(), 1);
            }
            Resolved::On { .. } => panic!("expected no stream"),
        }
    }

    #[tokio::test]
    async fn missing_settings_mean_no_stream_and_one_line() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), ".buckconfig", "[cells]\n  root = .\n");
        let config = load(dir.path(), &["buck2", "build"]).await;
        match resolve(&config, &EnvOverrides::default(), env_none).unwrap() {
            Resolved::Off(reason) => {
                assert!(reason.starts_with("BES off:"), "{reason}");
                assert_eq!(reason.lines().count(), 1);
            }
            Resolved::On { .. } => panic!("expected no stream"),
        }

        write(
            dir.path(),
            ".buckconfig",
            "[cells]\n  root = .\n\n[bes]\n  connection = re_client\n",
        );
        let config = load(dir.path(), &["buck2", "build"]).await;
        match resolve(&config, &EnvOverrides::default(), env_none).unwrap() {
            Resolved::Off(reason) => assert!(reason.contains("engine_address"), "{reason}"),
            Resolved::On { .. } => panic!("expected no stream"),
        }
    }

    #[test]
    fn config_args_follow_the_clients_flags() {
        let wd = Path::new("/work/dir");
        let argv: Vec<String> = [
            "buck2",
            "build",
            "-c",
            "a.b=1",
            "--config=c.d=2",
            "-ce.f=3",
            "--config-file",
            "rel.bcfg",
            "--config-file=/abs.bcfg",
            "-c",
            "cell//g.h=4",
            "@mode/opt",
            "//:t",
            "--",
            "-c",
            "after.dashdash=5",
        ]
        .iter()
        .map(|s| (*s).to_owned())
        .collect();
        let args = config_args_from_argv(&argv, wd);
        let got: Vec<(i32, String)> = args
            .overrides
            .iter()
            .map(|o| (o.config_type, o.config_override.clone()))
            .collect();
        let v = ConfigType::Value as i32;
        let f = ConfigType::File as i32;
        assert_eq!(
            got,
            vec![
                (v, "a.b=1".to_owned()),
                (v, "c.d=2".to_owned()),
                (v, "e.f=3".to_owned()),
                (f, wd.join("rel.bcfg").to_string_lossy().into_owned()),
                (f, "/abs.bcfg".to_owned()),
            ]
        );
        assert_eq!(args.not_honoured.len(), 2, "{:?}", args.not_honoured);
    }
}

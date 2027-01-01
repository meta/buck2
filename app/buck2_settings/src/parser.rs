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
use std::ffi::OsStr;
use std::sync::Arc;

use buck2_core::buck2_env;
use buck2_core::fs::project::ProjectRoot;
#[cfg(fbcode_build)]
use buck2_core::soft_error_or_panic;
use buck2_error::BuckErrorContext;
use buck2_fs::fs_util;
use buck2_fs::paths::abs_path::AbsPath;
use buck2_fs::paths::abs_path::AbsPathBuf;
use buck2_fs::paths::file_name::FileName;
use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::BuckSettings;
use crate::metadata::OverrideSource;
use crate::metadata::SectionMetadata;
use crate::metadata::SettingKeyRef;
use crate::metadata::SettingSource;
use crate::metadata::find_setting_metadata;
use crate::path::DEFAULT_SETTINGS_SOURCES;
use crate::path::DOT_BUCKSETTINGS;
use crate::path::SettingsSource as SettingsPathSource;
#[cfg(fbcode_build)]
use crate::path::isolation_dir_rollouts_path;
#[cfg(fbcode_build)]
use crate::path::job_rollout_candidates;
#[cfg(fbcode_build)]
use crate::path::present_job_rollout_candidates;
#[cfg(fbcode_build)]
use crate::path::rollouts_path;
#[cfg(fbcode_build)]
use crate::path::unidaemon_rollouts_path;
#[cfg(fbcode_build)]
use crate::rollouts::SelectedRollout;
#[cfg(fbcode_build)]
use crate::rollouts::select_rollout_table;
use crate::settings::ALL_SECTION_METADATA;
use crate::settings::BuckSettingsData;

/// Where a setting's value came from. A key no layer set has no origin.
#[derive(Debug, Clone, PartialEq, Eq, derive_more::Display, Serialize)]
#[serde(tag = "kind", content = "path", rename_all = "snake_case")]
pub enum SettingOrigin {
    /// The repository's `.bucksettings.toml`.
    #[display("repository settings file `{_0}`")]
    Repository(AbsPathBuf),
    /// The user's home `.bucksettings.local.toml`.
    #[display("home local settings file `{_0}`")]
    HomeLocal(AbsPathBuf),
    /// The repository's `.bucksettings.local.toml`.
    #[display("repository local settings file `{_0}`")]
    RepoLocal(AbsPathBuf),
    /// The wrapper's rollout cache.
    #[display("rollout cache `{_0}`")]
    Rollout(AbsPathBuf),
    #[display("`--setting`")]
    CommandLine,
    /// The buckconfig key a setting declares as its fallback. An origin in
    /// reports only, never a layer.
    #[display("buckconfig `{_0}`")]
    Buckconfig(String),
}

impl SettingOrigin {
    fn setting_source(&self) -> SettingSource {
        match self {
            Self::Repository(_) => SettingSource::Base,
            Self::Rollout(_) => SettingSource::Rollout,
            Self::HomeLocal(_) => SettingSource::Override(OverrideSource::HomeLocalSettings),
            Self::RepoLocal(_) => SettingSource::Override(OverrideSource::RepoLocalSettings),
            Self::CommandLine => SettingSource::Override(OverrideSource::CommandLine),
            // Never merged as a layer, so never checked against a policy.
            Self::Buckconfig(_) => SettingSource::Base,
        }
    }
}

/// A settings file or flag the parser considered.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SettingsLayerReport {
    pub origin: SettingOrigin,
    /// Whether the layer contributed: a file that exists and parsed, a flag.
    pub applied: bool,
    /// What the layer held but did not contribute. Only the rollout cache
    /// tolerates that; any other layer fails the command instead.
    pub ignored: Vec<IgnoredSetting>,
}

/// Rollout content that was not applied, and why.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct IgnoredSetting {
    /// `section.key`, or `section` when a whole section was skipped; `None`
    /// when the whole file was.
    pub setting: Option<String>,
    pub reason: String,
}

impl IgnoredSetting {
    #[cfg(fbcode_build)]
    pub(crate) fn key(section: &str, key: &str, reason: impl Into<String>) -> Self {
        Self {
            setting: Some(format!("{section}.{key}")),
            reason: reason.into(),
        }
    }

    #[cfg(fbcode_build)]
    pub(crate) fn section(section: &str, reason: impl Into<String>) -> Self {
        Self {
            setting: Some(section.to_owned()),
            reason: reason.into(),
        }
    }

    #[cfg(fbcode_build)]
    fn layer(reason: impl Into<String>) -> Self {
        Self {
            setting: None,
            reason: reason.into(),
        }
    }
}

/// Settings together with the layers they came from.
#[derive(Debug)]
pub struct ResolvedSettings {
    pub settings: BuckSettings,
    /// Lowest priority first.
    pub layers: Vec<SettingsLayerReport>,
    origins: BTreeMap<(String, String), Arc<SettingOrigin>>,
}

impl ResolvedSettings {
    /// Where the winning value of `section.key` came from; `None` when no
    /// layer set it.
    pub fn origin(&self, section: &str, key: &str) -> Option<&SettingOrigin> {
        self.origins
            .get(&(section.to_owned(), key.to_owned()))
            .map(Arc::as_ref)
    }
}

#[derive(buck2_error::Error, Debug)]
#[buck2(input)]
enum SettingsError {
    #[error("Error parsing buck settings: {0}")]
    Parse(toml::de::Error),
    #[error("Buck setting `{key}` cannot be overridden from {origin}")]
    InvalidOverride {
        key: String,
        origin: Arc<SettingOrigin>,
    },
}

/// Settings parsed from a single source.
#[derive(Clone, Debug)]
struct SettingsLayer {
    provenance: Arc<SettingOrigin>,
    table: toml::Table,
}

/// The rollout layer and what was left out of it.
#[derive(Default)]
struct RolloutLayer {
    /// The rollout cache read, or the last one tried. `None` when there is none to read.
    origin: Option<SettingOrigin>,
    layer: Option<SettingsLayer>,
    ignored: Vec<IgnoredSetting>,
}

impl SettingsLayer {
    fn new(origin: SettingOrigin, table: toml::Table) -> Self {
        Self {
            provenance: Arc::new(origin),
            table,
        }
    }

    fn setting_flag(table: toml::Table) -> Self {
        Self::new(SettingOrigin::CommandLine, table)
    }

    /// Validates that every declared setting in this layer is allowed by its override policy.
    fn validate(&self, sections: &[SectionMetadata]) -> buck2_error::Result<()> {
        for (section_name, value) in &self.table {
            let toml::Value::Table(section_table) = value else {
                continue;
            };
            for key_name in section_table.keys() {
                let key = SettingKeyRef {
                    section: section_name,
                    name: key_name,
                };
                let Some(metadata) = find_setting_metadata(sections, key) else {
                    continue;
                };
                if !metadata.allows_source(self.provenance.setting_source()) {
                    return Err(SettingsError::InvalidOverride {
                        key: format!("{section_name}.{key_name}"),
                        origin: Arc::clone(&self.provenance),
                    }
                    .into());
                }
            }
        }
        Ok(())
    }
}

/// A node in `MergedSettings`. Either a section or a setting value with provenance.
#[derive(Debug)]
enum SourcedValue {
    /// A settings section containing merged values.
    Section(MergedSettings),
    /// A setting value from one source, replaced by higher-priority sources during merging.
    Leaf {
        value: toml::Value,
        provenance: Arc<SettingOrigin>,
    },
}

impl SourcedValue {
    fn new(value: toml::Value, provenance: &Arc<SettingOrigin>) -> Self {
        match value {
            toml::Value::Table(table) => Self::Section(MergedSettings(
                table
                    .into_iter()
                    .map(|(key, value)| (key, Self::new(value, provenance)))
                    .collect(),
            )),
            value => Self::Leaf {
                value,
                provenance: Arc::clone(provenance),
            },
        }
    }

    fn into_value(self) -> toml::Value {
        match self {
            Self::Section(section) => toml::Value::Table(section.into_table()),
            Self::Leaf { value, .. } => value,
        }
    }
}

/// Recursively merged settings keyed by section or setting name at each level.
#[derive(Debug, Default)]
struct MergedSettings(BTreeMap<String, SourcedValue>);

impl MergedSettings {
    fn into_table(self) -> toml::Table {
        self.0
            .into_iter()
            .map(|(key, value)| (key, value.into_value()))
            .collect()
    }

    /// The origin of every `section.key` leaf.
    fn origins(&self) -> BTreeMap<(String, String), Arc<SettingOrigin>> {
        let mut origins = BTreeMap::new();
        for (section_name, section) in &self.0 {
            let SourcedValue::Section(section) = section else {
                continue;
            };
            for (name, value) in &section.0 {
                if let SourcedValue::Leaf { provenance, .. } = value {
                    origins.insert((section_name.clone(), name.clone()), Arc::clone(provenance));
                }
            }
        }
        origins
    }

    fn deserialize<T: DeserializeOwned>(self) -> buck2_error::Result<T> {
        Ok(toml::Value::Table(self.into_table())
            .try_into()
            .map_err(SettingsError::Parse)?)
    }
}

/// Parses a settings file into an untyped table.
fn parse_table(path: &AbsPath) -> buck2_error::Result<Option<toml::Table>> {
    let Some(content) = fs_util::read_to_string_if_exists(path)
        .with_buck_error_context(|| format!("Reading `{}`", path.display()))?
    else {
        return Ok(None);
    };

    let table = toml::from_str::<toml::Table>(&content)
        .map_err(SettingsError::Parse)
        .with_buck_error_context(|| format!("Parsing `{}`", path.display()))?;

    Ok(Some(table))
}

/// Parses settings files from lowest to highest priority.
/// The on-disk layers, lowest priority first, and a report of every file
/// considered, in the same order.
fn parse_layers(
    repo_root: &AbsPath,
    home_dir: Option<&AbsPath>,
    rollout: RolloutLayer,
) -> buck2_error::Result<(Vec<SettingsLayer>, Vec<SettingsLayerReport>)> {
    let mut base_layers = Vec::new();
    let mut base_reports = Vec::new();
    let mut local_layers = Vec::new();
    let mut local_reports = Vec::new();
    for source in DEFAULT_SETTINGS_SOURCES {
        let (path, origin, is_base) = match source {
            SettingsPathSource::RepoRootFile(name) if *name == DOT_BUCKSETTINGS => {
                let path = repo_root.join(name);
                let origin = SettingOrigin::Repository(path.clone());
                (path, origin, true)
            }
            SettingsPathSource::RepoRootFile(name) => {
                let path = repo_root.join(name);
                let origin = SettingOrigin::RepoLocal(path.clone());
                (path, origin, false)
            }
            SettingsPathSource::HomeFile(name) => {
                let Some(home_dir) = home_dir else {
                    continue;
                };
                let path = home_dir.join(name);
                let origin = SettingOrigin::HomeLocal(path.clone());
                (path, origin, false)
            }
        };
        let table = parse_table(&path)?;
        let (layers, reports) = if is_base {
            (&mut base_layers, &mut base_reports)
        } else {
            (&mut local_layers, &mut local_reports)
        };
        reports.push(SettingsLayerReport {
            origin: origin.clone(),
            applied: table.is_some(),
            ignored: Vec::new(),
        });
        if let Some(table) = table {
            layers.push(SettingsLayer::new(origin, table));
        }
    }

    if let Some(origin) = rollout.origin {
        base_reports.push(SettingsLayerReport {
            origin,
            applied: rollout.layer.is_some(),
            ignored: rollout.ignored,
        });
    }
    base_layers.extend(rollout.layer);
    base_layers.extend(local_layers);
    base_reports.extend(local_reports);
    Ok((base_layers, base_reports))
}

#[cfg(fbcode_build)]
fn try_load_rollout(path: &AbsPath) -> buck2_error::Result<Option<SelectedRollout>> {
    Ok(parse_table(path)?.map(select_rollout_table))
}

/// Which home-directory rollout cache layout to read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HomeRolloutCache {
    PerIsolationDir,
    LegacyOnly,
}

impl HomeRolloutCache {
    fn from_env() -> Self {
        Self::from_wrapper_env(
            std::env::var_os(buck2_wrapper_common::BUCK2_WRAPPER_ENV_VAR).as_deref(),
            std::env::var_os(buck2_wrapper_common::BUCK_WRAPPER_ISOLATION_DIR_ROLLOUTS_ENV_VAR)
                .as_deref(),
        )
    }

    /// A wrapper that sets `BUCK2_WRAPPER=1` without `BUCK_WRAPPER_ISOLATION_DIR_ROLLOUTS=1`
    /// refreshes only `~/.bucksettings.rollouts`, so ignore per-isolation-dir caches left
    /// behind by a newer wrapper.
    fn from_wrapper_env(
        launched_via_wrapper: Option<&OsStr>,
        isolation_dir_rollouts: Option<&OsStr>,
    ) -> Self {
        let via_wrapper = launched_via_wrapper == Some(OsStr::new("1"));
        let supports_isolation_dir = isolation_dir_rollouts == Some(OsStr::new("1"));
        if via_wrapper && !supports_isolation_dir {
            Self::LegacyOnly
        } else {
            Self::PerIsolationDir
        }
    }
}

/// Which rollout caches this invocation may read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RolloutCacheSource {
    /// Skip all rollout caches (e.g. under `BUCK2_TEST_E2E_DEFAULTS`).
    Disabled,
    /// Read only the home-directory rollout caches.
    HomeOnly(HomeRolloutCache),
    /// Read CI job rollout caches in `buck-out/.wrapper_cache` when any exists,
    /// falling back to the home-directory caches otherwise.
    JobOrHome(HomeRolloutCache),
}

impl RolloutCacheSource {
    fn from_env(e2e_defaults: bool) -> Self {
        Self::from_flags(
            e2e_defaults,
            buck2_wrapper_common::is_sandcastle(),
            HomeRolloutCache::from_env(),
        )
    }

    fn from_flags(e2e_defaults: bool, is_ci_job: bool, home_cache: HomeRolloutCache) -> Self {
        if e2e_defaults {
            Self::Disabled
        } else if is_ci_job {
            Self::JobOrHome(home_cache)
        } else {
            Self::HomeOnly(home_cache)
        }
    }
}

/// Candidate rollout cache paths in priority order for `home_dir`.
#[cfg(fbcode_build)]
fn home_rollout_candidates(
    home_dir: &AbsPath,
    isolation_dir: Option<&FileName>,
    cache: HomeRolloutCache,
) -> Vec<AbsPathBuf> {
    if cache == HomeRolloutCache::LegacyOnly {
        return vec![rollouts_path(home_dir)];
    }
    let mut candidates = Vec::with_capacity(3);
    if let Some(isolation_dir) = isolation_dir {
        candidates.push(isolation_dir_rollouts_path(home_dir, isolation_dir));
    }
    candidates.push(unidaemon_rollouts_path(home_dir));
    candidates.push(rollouts_path(home_dir));
    candidates
}

/// Loads the first rollout cache present in `candidates`.
///
/// Missing files (`Ok(None)`) fall through to the next candidate; an existing
/// file (even empty or unreadable) stops the search so a present cache does not
/// fall back to a broader one. When every candidate is missing, reports the
/// first candidate as the origin.
#[cfg(fbcode_build)]
fn load_first_present_rollout(
    candidates: &[AbsPathBuf],
) -> (AbsPathBuf, buck2_error::Result<Option<SelectedRollout>>) {
    let mut iter = candidates.iter();
    let first = iter
        .next()
        .expect("candidates should contain at least one rollout cache path");
    for path in std::iter::once(first).chain(iter) {
        match try_load_rollout(path) {
            Ok(None) => continue,
            result => return (path.clone(), result),
        }
    }
    (first.clone(), Ok(None))
}

/// Loads the rollout layer. Nothing in the cache fails the command: a file
/// that cannot be read or parsed is skipped whole, and a stanza's unusable
/// keys are skipped one by one. Both are reported and logged, not shown: the
/// user cannot do anything about the wrapper's cache.
///
/// In a CI job (`RolloutCacheSource::JobOrHome`), reads the job's own caches in
/// its `buck-out` when the wrapper wrote any, in place of every home-directory
/// cache below: those can be shared with other jobs. The job caches use the same
/// layout and priority as the home ones. Outside CI (`RolloutCacheSource::HomeOnly`),
/// ignores any job caches left in `buck-out` and reads only the home caches:
/// without an `isolation_dir` (a daemon shared between isolation dirs), reads the
/// `unidaemon` cache, falling back to the legacy cache if `unidaemon` is absent;
/// with an `isolation_dir`, reads that isolation dir's own cache, falling back to
/// `unidaemon` and then the legacy cache when absent.
#[cfg(fbcode_build)]
fn rollout_layer(
    repo_root: &AbsPath,
    home_dir: Option<&AbsPath>,
    isolation_dir: Option<&FileName>,
    source: RolloutCacheSource,
) -> RolloutLayer {
    let (probe_job, home_cache) = match source {
        RolloutCacheSource::Disabled => return RolloutLayer::default(),
        RolloutCacheSource::HomeOnly(cache) => (false, cache),
        RolloutCacheSource::JobOrHome(cache) => (true, cache),
    };
    let job_candidates = if probe_job {
        present_job_rollout_candidates(&job_rollout_candidates(repo_root, isolation_dir))
    } else {
        Vec::new()
    };
    let (path, loaded) = if !job_candidates.is_empty() {
        load_first_present_rollout(&job_candidates)
    } else {
        let Some(home_dir) = home_dir else {
            return RolloutLayer::default();
        };
        load_first_present_rollout(&home_rollout_candidates(
            home_dir,
            isolation_dir,
            home_cache,
        ))
    };
    let selected = match loaded {
        Ok(Some(selected)) => selected,
        Ok(None) => {
            return RolloutLayer {
                origin: Some(SettingOrigin::Rollout(path)),
                ..RolloutLayer::default()
            };
        }
        Err(error) => {
            let reason = format!("{error:#}");
            soft_error_or_panic!(
                "buck_settings_rollout_ignored",
                error.context("Ignoring the settings rollout cache")
            );
            return RolloutLayer {
                origin: Some(SettingOrigin::Rollout(path)),
                layer: None,
                ignored: vec![IgnoredSetting::layer(reason)],
            };
        }
    };
    if !selected.ignored.is_empty() {
        let ignored: Vec<String> = selected
            .ignored
            .iter()
            .map(|ignored| {
                format!(
                    "{}: {}",
                    ignored.setting.as_deref().unwrap_or("file"),
                    ignored.reason
                )
            })
            .collect();
        soft_error_or_panic!(
            "buck_settings_rollout_ignored",
            buck2_error::buck2_error!(
                buck2_error::ErrorTag::Input,
                "Ignored parts of the settings rollout cache `{path}`: [{}]",
                ignored.join(", ")
            )
        );
    }
    let origin = SettingOrigin::Rollout(path);
    let layer =
        (!selected.layer.is_empty()).then(|| SettingsLayer::new(origin.clone(), selected.layer));
    RolloutLayer {
        origin: Some(origin),
        layer,
        ignored: selected.ignored,
    }
}

#[cfg(not(fbcode_build))]
fn rollout_layer(
    _repo_root: &AbsPath,
    _home_dir: Option<&AbsPath>,
    _isolation_dir: Option<&FileName>,
    _source: RolloutCacheSource,
) -> RolloutLayer {
    RolloutLayer::default()
}

/// Recursively merges overlay into base. Overlay values take precedence over base values.
/// TOML tables are merged recursively by key instead of replaced atomically.
fn merge(base: &mut MergedSettings, overlay: toml::Table, provenance: &Arc<SettingOrigin>) {
    for (k, v) in overlay {
        match (base.0.get_mut(&k), v) {
            (Some(SourcedValue::Section(base_section)), toml::Value::Table(overlay_table)) => {
                merge(base_section, overlay_table, provenance);
            }
            (_, v) => {
                base.0.insert(k, SourcedValue::new(v, provenance));
            }
        }
    }
}

fn merge_layers(layers: Vec<SettingsLayer>) -> MergedSettings {
    let mut merged = MergedSettings::default();
    for SettingsLayer { provenance, table } in layers {
        merge(&mut merged, table, &provenance);
    }
    merged
}

fn resolve_with_sections<T: DeserializeOwned>(
    layers: Vec<SettingsLayer>,
    sections: &[SectionMetadata],
) -> buck2_error::Result<(T, BTreeMap<(String, String), Arc<SettingOrigin>>)> {
    for layer in &layers {
        layer.validate(sections)?;
    }
    let merged = merge_layers(layers);
    let origins = merged.origins();
    let data: T = merged.deserialize()?;
    Ok((data, origins))
}

fn resolve_layers(
    layers: Vec<SettingsLayer>,
    reports: Vec<SettingsLayerReport>,
) -> buck2_error::Result<ResolvedSettings> {
    let (data, origins) = resolve_with_sections::<BuckSettingsData>(layers, ALL_SECTION_METADATA)?;
    Ok(ResolvedSettings {
        settings: data.into(),
        layers: reports,
        origins,
    })
}

fn resolve(layers: Vec<SettingsLayer>) -> buck2_error::Result<BuckSettings> {
    Ok(resolve_layers(layers, Vec::new())?.settings)
}

/// Resolves `tables` as if each were a `--setting` layer. For tests.
pub fn resolve_setting_flags(tables: Vec<toml::Table>) -> buck2_error::Result<BuckSettings> {
    resolve(
        tables
            .into_iter()
            .map(SettingsLayer::setting_flag)
            .collect(),
    )
}

/// Resolves the settings of an invocation in `isolation_dir`, which picks the rollout cache.
/// Without one, reads only the rollout cache shared by every isolation dir, whose rollouts don't
/// depend on the isolation dir, as a daemon shared between isolation dirs needs.
pub fn parse_settings(
    project_fs: &ProjectRoot,
    isolation_dir: Option<&FileName>,
    settings_args: &[toml::Table],
) -> buck2_error::Result<BuckSettings> {
    Ok(resolve_settings(project_fs, isolation_dir, settings_args)?.settings)
}

/// Like [`parse_settings`], keeping where each value came from.
pub fn resolve_settings(
    project_fs: &ProjectRoot,
    isolation_dir: Option<&FileName>,
    settings_args: &[toml::Table],
) -> buck2_error::Result<ResolvedSettings> {
    let repo_root = project_fs.root().as_abs_path();
    // Under the harness variable the command takes no home settings and no
    // rollout cache.
    let e2e_defaults = buck2_env!(
        crate::E2E_TEST_DEFAULTS_ENV_VAR,
        bool,
        applicability = testing
    )?;
    let home_dir = if e2e_defaults { None } else { dirs::home_dir() };
    let home_dir = home_dir.map(AbsPathBuf::new).transpose()?;
    resolve_settings_with_home_and_cache(
        repo_root,
        home_dir.as_deref(),
        isolation_dir,
        RolloutCacheSource::from_env(e2e_defaults),
        settings_args,
    )
}

/// The default isolation dir. For tests.
#[cfg(test)]
pub(crate) fn default_isolation_dir() -> &'static FileName {
    FileName::new(buck2_wrapper_common::DEFAULT_ISOLATION_DIR)
        .expect("The default isolation dir is a valid file name")
}

/// Settings of an invocation in the default isolation dir. For tests.
#[cfg(test)]
fn parse_settings_with_home(
    repo_root: &AbsPath,
    home_dir: Option<&AbsPath>,
    settings_args: &[toml::Table],
) -> buck2_error::Result<BuckSettings> {
    Ok(resolve_settings_with_home(
        repo_root,
        home_dir,
        Some(default_isolation_dir()),
        settings_args,
    )?
    .settings)
}

#[cfg(test)]
pub(crate) fn resolve_settings_with_home(
    repo_root: &AbsPath,
    home_dir: Option<&AbsPath>,
    isolation_dir: Option<&FileName>,
    settings_args: &[toml::Table],
) -> buck2_error::Result<ResolvedSettings> {
    resolve_settings_with_home_and_cache(
        repo_root,
        home_dir,
        isolation_dir,
        RolloutCacheSource::HomeOnly(HomeRolloutCache::PerIsolationDir),
        settings_args,
    )
}

fn resolve_settings_with_home_and_cache(
    repo_root: &AbsPath,
    home_dir: Option<&AbsPath>,
    isolation_dir: Option<&FileName>,
    rollout_cache: RolloutCacheSource,
    settings_args: &[toml::Table],
) -> buck2_error::Result<ResolvedSettings> {
    let (mut layers, mut reports) = parse_layers(
        repo_root,
        home_dir,
        rollout_layer(repo_root, home_dir, isolation_dir, rollout_cache),
    )?;
    for table in settings_args {
        reports.push(SettingsLayerReport {
            origin: SettingOrigin::CommandLine,
            applied: true,
            ignored: Vec::new(),
        });
        layers.push(SettingsLayer::setting_flag(table.clone()));
    }
    resolve_layers(layers, reports)
}

/// Parses TOML that is known to be valid. For tests.
pub fn table(content: &str) -> toml::Table {
    toml::from_str(content).unwrap()
}

#[cfg(test)]
mod tests {
    use buck2_core::fs::project::ProjectRootTemp;

    use super::*;
    use crate::args::SettingOverride;
    use crate::args::parse_setting_flag_arg;
    use crate::buckconfig::NoBuckconfig;
    use crate::metadata::SectionScope;
    use crate::metadata::SettingKeyMetadata;
    use crate::metadata::SettingsSection;
    use crate::settings::testing::TestBuckSettingsData;
    use crate::settings::testing::TestSection;
    use crate::test_fixture::ProbeSection;
    use crate::test_fixture::ProbeSettingsData;

    impl MergedSettings {
        fn provenance(&self, key: SettingKeyRef<'_>) -> Option<&SettingOrigin> {
            let value = match self.0.get(key.section)? {
                SourcedValue::Section(section) => section.0.get(key.name)?,
                SourcedValue::Leaf { .. } => return None,
            };
            match value {
                SourcedValue::Leaf { provenance, .. } => Some(provenance),
                SourcedValue::Section(_) => None,
            }
        }
    }

    const TEST_FLAG_METADATA: SettingKeyMetadata =
        SettingKeyMetadata::for_test("test_flag", &[OverrideSource::CommandLine]);

    const TEST_FLAG_NOT_OVERRIDABLE: &[SettingKeyMetadata] =
        &[SettingKeyMetadata::for_test("test_flag", &[])];

    const TEST_SETTINGS_METADATA: &[SettingKeyMetadata] = &[
        SettingKeyMetadata::for_test(
            "test_flag",
            &[
                OverrideSource::CommandLine,
                OverrideSource::HomeLocalSettings,
                OverrideSource::RepoLocalSettings,
            ],
        ),
        SettingKeyMetadata::for_test(
            "test_value",
            &[
                OverrideSource::CommandLine,
                OverrideSource::HomeLocalSettings,
                OverrideSource::RepoLocalSettings,
            ],
        ),
    ];

    fn resolve_with_metadata<T: DeserializeOwned>(
        layers: Vec<SettingsLayer>,
        metadata: &'static [SettingKeyMetadata],
    ) -> buck2_error::Result<T> {
        let sections = [SectionMetadata {
            section_name: "test_section",
            section_version: 0,
            scope: SectionScope::Daemon,
            doc: "",
            settings: metadata,
        }];
        let (data, _origins) = resolve_with_sections(layers, &sections)?;
        Ok(data)
    }

    fn resolve_from_files_and_args(
        repo_files: &[(&str, &str)],
        home_files: &[(&str, &str)],
        settings_args: &[&str],
    ) -> buck2_error::Result<TestBuckSettingsData> {
        let repo = ProjectRootTemp::new()?;
        for (name, content) in repo_files {
            repo.write_file(name, content);
        }
        let home = ProjectRootTemp::new()?;
        for (name, content) in home_files {
            home.write_file(name, content);
        }
        let (mut layers, _reports) = parse_layers(
            repo.path().root().as_abs_path(),
            Some(home.path().root().as_abs_path()),
            RolloutLayer::default(),
        )?;
        layers.extend(
            settings_args
                .iter()
                .map(|arg| parse_setting_flag_arg(arg).map(SettingOverride::into_table))
                .map(|result| result.map(SettingsLayer::setting_flag))
                .collect::<buck2_error::Result<Vec<_>>>()?,
        );
        resolve_with_metadata(layers, TEST_SETTINGS_METADATA)
    }

    #[cfg(fbcode_build)]
    mod rollouts {
        use buck2_core::fs::project::ProjectRootTemp;
        use buck2_fs::paths::file_name::FileName;

        use super::*;
        use crate::path::DOT_BUCKSETTINGS_LOCAL;
        use crate::settings::ALL_SECTION_METADATA;

        const REPO_URL: &str = "https://repo/";

        fn compiled_version(section_name: &str) -> u32 {
            ALL_SECTION_METADATA
                .iter()
                .find(|section| section.section_name == section_name)
                .expect("The production registry contains the requested section")
                .section_version
        }

        fn rollout_toml(settings: &str) -> String {
            format!(
                "[log_download.{}]\n{settings}\n",
                compiled_version("log_download")
            )
        }

        fn hydration_rollout_toml(settings: &str) -> String {
            format!(
                "[hydration.{}]\n{settings}\n",
                compiled_version("hydration")
            )
        }

        fn rollout_path(home: &ProjectRootTemp) -> AbsPathBuf {
            home.path()
                .root()
                .as_abs_path()
                .join(buck2_wrapper_common::SETTINGS_ROLLOUTS_FILENAME)
        }

        fn write_rollout(home: &ProjectRootTemp, content: &[u8]) {
            std::fs::write(rollout_path(home).as_path(), content)
                .expect("Writing rollout test data should succeed");
        }

        fn settings_with_rollout(content: Option<&[u8]>) -> buck2_error::Result<BuckSettings> {
            let repo = ProjectRootTemp::new()?;
            repo.write_file(
                DOT_BUCKSETTINGS,
                &format!("[log_download]\nlog_url = \"{REPO_URL}\"\n"),
            );
            let home = ProjectRootTemp::new()?;
            if let Some(content) = content {
                write_rollout(&home, content);
            }
            parse_settings_with_home(
                repo.path().root().as_abs_path(),
                Some(home.path().root().as_abs_path()),
                &[],
            )
        }

        fn parse_ci_settings_with_home(
            repo_root: &AbsPath,
            home_dir: Option<&AbsPath>,
        ) -> buck2_error::Result<BuckSettings> {
            Ok(resolve_settings_with_home_and_cache(
                repo_root,
                home_dir,
                Some(default_isolation_dir()),
                RolloutCacheSource::JobOrHome(HomeRolloutCache::PerIsolationDir),
                &[],
            )?
            .settings)
        }

        #[test]
        fn job_rollouts_file_replaces_the_home_rollouts() -> buck2_error::Result<()> {
            let repo = ProjectRootTemp::new()?;
            repo.write_file(
                DOT_BUCKSETTINGS,
                &format!("[log_download]\nlog_url = \"{REPO_URL}\"\n"),
            );
            let home = ProjectRootTemp::new()?;
            write_rollout(
                &home,
                rollout_toml("log_url = \"https://home-rollout/\"").as_bytes(),
            );
            let repo_root = repo.path().root().as_abs_path();
            let home_dir = home.path().root().as_abs_path();
            let log_url = || -> buck2_error::Result<Option<String>> {
                let settings = parse_ci_settings_with_home(repo_root, Some(home_dir))?;
                settings.daemon.log_download.log_url(&mut NoBuckconfig)
            };
            assert_eq!(
                log_url()?.as_deref(),
                Some("https://home-rollout/"),
                "Without a job file the home directory rollouts apply"
            );

            let job_file = buck2_wrapper_common::job_isolation_dir_rollouts_path(
                repo_root.as_path(),
                buck2_wrapper_common::DEFAULT_ISOLATION_DIR,
            );
            std::fs::create_dir_all(job_file.parent().expect("The job file has a parent"))
                .expect("Creating the job directory should succeed");
            std::fs::write(&job_file, b"").expect("Writing the job file should succeed");
            assert_eq!(
                log_url()?.as_deref(),
                Some(REPO_URL),
                "An empty job isolation-dir file applies no rollouts, whatever the home directory holds"
            );

            std::fs::write(
                &job_file,
                rollout_toml("log_url = \"https://job-rollout/\"").as_bytes(),
            )
            .expect("Writing the job file should succeed");
            assert_eq!(log_url()?.as_deref(), Some("https://job-rollout/"));

            // Without its own job cache, the default isolation dir falls back to the
            // job's shared cache before any home cache.
            std::fs::remove_file(&job_file)
                .expect("Removing the job isolation file should succeed");
            let job_shared = buck2_wrapper_common::job_unidaemon_rollouts_path(repo_root.as_path());
            std::fs::create_dir_all(job_shared.parent().expect("The job file has a parent"))
                .expect("Creating the job directory should succeed");
            std::fs::write(
                &job_shared,
                rollout_toml("log_url = \"https://job-shared/\"").as_bytes(),
            )
            .expect("Writing the job shared file should succeed");
            assert_eq!(log_url()?.as_deref(), Some("https://job-shared/"));
            Ok(())
        }

        #[test]
        fn job_legacy_rollouts_file_seals_the_job_rollouts() -> buck2_error::Result<()> {
            let repo = ProjectRootTemp::new()?;
            repo.write_file(
                DOT_BUCKSETTINGS,
                &format!("[log_download]\nlog_url = \"{REPO_URL}\"\n"),
            );
            let home = ProjectRootTemp::new()?;
            write_rollout(
                &home,
                rollout_toml("log_url = \"https://home-rollout/\"").as_bytes(),
            );
            let repo_root = repo.path().root().as_abs_path();
            let job_file = buck2_wrapper_common::job_settings_rollouts_path(repo_root.as_path());
            std::fs::create_dir_all(job_file.parent().expect("The job file has a parent"))
                .expect("Creating the job directory should succeed");
            std::fs::write(&job_file, b"").expect("Writing the job file should succeed");

            let settings =
                parse_ci_settings_with_home(repo_root, Some(home.path().root().as_abs_path()))?;
            assert_eq!(
                settings
                    .daemon
                    .log_download
                    .log_url(&mut NoBuckconfig)?
                    .as_deref(),
                Some(REPO_URL),
                "An empty legacy job file seals the job, whatever the home directory holds"
            );
            Ok(())
        }

        #[test]
        fn unprobeable_job_rollouts_file_falls_back_to_the_home_rollouts() -> buck2_error::Result<()>
        {
            let repo = ProjectRootTemp::new()?;
            repo.write_file(
                DOT_BUCKSETTINGS,
                &format!("[log_download]\nlog_url = \"{REPO_URL}\"\n"),
            );
            let home = ProjectRootTemp::new()?;
            write_rollout(
                &home,
                rollout_toml("log_url = \"https://home-rollout/\"").as_bytes(),
            );
            // A regular file where the job cache directory would be makes probing the
            // job file error (ENOTDIR), rather than reporting it absent.
            let cache_dir = repo
                .path()
                .root()
                .as_abs_path()
                .join("buck-out")
                .join(".wrapper_cache");
            std::fs::create_dir_all(cache_dir.parent().expect("buck-out has a parent"))
                .expect("Creating buck-out should succeed");
            std::fs::write(cache_dir.as_path(), b"not a directory")
                .expect("Writing the cache path should succeed");

            let settings = parse_ci_settings_with_home(
                repo.path().root().as_abs_path(),
                Some(home.path().root().as_abs_path()),
            )?;
            assert_eq!(
                settings
                    .daemon
                    .log_download
                    .log_url(&mut NoBuckconfig)?
                    .as_deref(),
                Some("https://home-rollout/"),
                "A job file that cannot be probed must not fail settings resolution"
            );
            Ok(())
        }

        #[test]
        fn blocked_job_isolation_dir_falls_back_to_the_job_shared_rollouts()
        -> buck2_error::Result<()> {
            let repo = ProjectRootTemp::new()?;
            repo.write_file(
                DOT_BUCKSETTINGS,
                &format!("[log_download]\nlog_url = \"{REPO_URL}\"\n"),
            );
            let home = ProjectRootTemp::new()?;
            write_rollout(
                &home,
                rollout_toml("log_url = \"https://home-rollout/\"").as_bytes(),
            );
            let repo_root = repo.path().root().as_abs_path();
            // A regular file where the job `isolation-dirs` directory would be makes
            // probing the isolation-dir cache error (ENOTDIR), rather than reporting
            // it absent; the job's shared cache behind it is intact.
            let job_shared = buck2_wrapper_common::job_unidaemon_rollouts_path(repo_root.as_path());
            std::fs::create_dir_all(job_shared.parent().expect("The job file has a parent"))
                .expect("Creating the job directory should succeed");
            std::fs::write(
                &job_shared,
                rollout_toml("log_url = \"https://job-shared/\"").as_bytes(),
            )
            .expect("Writing the job shared file should succeed");
            std::fs::write(
                repo_root
                    .join("buck-out/.wrapper_cache/.buck/bucksettings-rollouts/isolation-dirs")
                    .as_path(),
                b"not a directory",
            )
            .expect("Blocking the job isolation-dirs path should succeed");

            let settings =
                parse_ci_settings_with_home(repo_root, Some(home.path().root().as_abs_path()))?;
            assert_eq!(
                settings
                    .daemon
                    .log_download
                    .log_url(&mut NoBuckconfig)?
                    .as_deref(),
                Some("https://job-shared/"),
                "A blocked job isolation-dir path must not hide the job's shared cache"
            );
            Ok(())
        }

        #[test]
        fn directory_at_job_rollouts_path_falls_back_to_the_home_rollouts()
        -> buck2_error::Result<()> {
            let repo = ProjectRootTemp::new()?;
            repo.write_file(
                DOT_BUCKSETTINGS,
                &format!("[log_download]\nlog_url = \"{REPO_URL}\"\n"),
            );
            let home = ProjectRootTemp::new()?;
            write_rollout(
                &home,
                rollout_toml("log_url = \"https://home-rollout/\"").as_bytes(),
            );
            let repo_root = repo.path().root().as_abs_path();
            let job_file = buck2_wrapper_common::job_isolation_dir_rollouts_path(
                repo_root.as_path(),
                buck2_wrapper_common::DEFAULT_ISOLATION_DIR,
            );
            std::fs::create_dir_all(&job_file)
                .expect("Creating a directory at the job file path should succeed");

            let settings =
                parse_ci_settings_with_home(repo_root, Some(home.path().root().as_abs_path()))?;
            assert_eq!(
                settings
                    .daemon
                    .log_download
                    .log_url(&mut NoBuckconfig)?
                    .as_deref(),
                Some("https://home-rollout/"),
                "A directory at a job cache path must not hide the home rollouts"
            );
            Ok(())
        }

        #[test]
        fn non_ci_ignores_retained_job_rollouts() -> buck2_error::Result<()> {
            let repo = ProjectRootTemp::new()?;
            repo.write_file(
                DOT_BUCKSETTINGS,
                &format!("[log_download]\nlog_url = \"{REPO_URL}\"\n"),
            );
            let home = ProjectRootTemp::new()?;
            write_rollout(
                &home,
                rollout_toml("log_url = \"https://home-rollout/\"").as_bytes(),
            );
            let repo_root = repo.path().root().as_abs_path();
            let home_dir = home.path().root().as_abs_path();

            let job_seal = buck2_wrapper_common::job_settings_rollouts_path(repo_root.as_path());
            std::fs::create_dir_all(job_seal.parent().expect("The job file has a parent"))
                .expect("Creating the job directory should succeed");
            std::fs::write(&job_seal, b"").expect("Writing the empty job seal should succeed");

            let settings = parse_settings_with_home(repo_root, Some(home_dir), &[])?;
            assert_eq!(
                settings
                    .daemon
                    .log_download
                    .log_url(&mut NoBuckconfig)?
                    .as_deref(),
                Some("https://home-rollout/"),
                "Outside CI, an empty retained job seal must not suppress home rollouts"
            );

            let job_file = buck2_wrapper_common::job_isolation_dir_rollouts_path(
                repo_root.as_path(),
                buck2_wrapper_common::DEFAULT_ISOLATION_DIR,
            );
            std::fs::create_dir_all(job_file.parent().expect("The job file has a parent"))
                .expect("Creating the job directory should succeed");
            std::fs::write(
                &job_file,
                rollout_toml("log_url = \"https://job-rollout/\"").as_bytes(),
            )
            .expect("Writing the job file should succeed");

            let settings = parse_settings_with_home(repo_root, Some(home_dir), &[])?;
            assert_eq!(
                settings
                    .daemon
                    .log_download
                    .log_url(&mut NoBuckconfig)?
                    .as_deref(),
                Some("https://home-rollout/"),
                "Outside CI, a populated retained job cache must not override home rollouts"
            );
            Ok(())
        }

        #[test]
        fn disabled_rollout_source_skips_job_and_home_rollouts() -> buck2_error::Result<()> {
            let repo = ProjectRootTemp::new()?;
            repo.write_file(
                DOT_BUCKSETTINGS,
                &format!("[log_download]\nlog_url = \"{REPO_URL}\"\n"),
            );
            let home = ProjectRootTemp::new()?;
            write_rollout(
                &home,
                rollout_toml("log_url = \"https://home-rollout/\"").as_bytes(),
            );
            let repo_root = repo.path().root().as_abs_path();
            let job_file = buck2_wrapper_common::job_isolation_dir_rollouts_path(
                repo_root.as_path(),
                buck2_wrapper_common::DEFAULT_ISOLATION_DIR,
            );
            std::fs::create_dir_all(job_file.parent().expect("The job file has a parent"))
                .expect("Creating the job directory should succeed");
            std::fs::write(
                &job_file,
                rollout_toml("log_url = \"https://job-rollout/\"").as_bytes(),
            )
            .expect("Writing the job file should succeed");

            for home_dir in [None, Some(home.path().root().as_abs_path())] {
                let resolved = resolve_settings_with_home_and_cache(
                    repo_root,
                    home_dir,
                    Some(default_isolation_dir()),
                    RolloutCacheSource::Disabled,
                    &[],
                )?;
                assert_eq!(
                    resolved
                        .settings
                        .daemon
                        .log_download
                        .log_url(&mut NoBuckconfig)?
                        .as_deref(),
                    Some(REPO_URL),
                    "Disabled rollout source must skip both job and home caches"
                );
            }
            Ok(())
        }

        #[test]
        fn rollout_cache_source_selects_scope_from_flags() {
            let per_dir = HomeRolloutCache::PerIsolationDir;
            let legacy = HomeRolloutCache::LegacyOnly;
            for (e2e_defaults, is_ci_job, home_cache, expected) in [
                (true, false, per_dir, RolloutCacheSource::Disabled),
                (true, true, per_dir, RolloutCacheSource::Disabled),
                (true, true, legacy, RolloutCacheSource::Disabled),
                (false, false, per_dir, RolloutCacheSource::HomeOnly(per_dir)),
                (false, false, legacy, RolloutCacheSource::HomeOnly(legacy)),
                (false, true, per_dir, RolloutCacheSource::JobOrHome(per_dir)),
                (false, true, legacy, RolloutCacheSource::JobOrHome(legacy)),
            ] {
                assert_eq!(
                    RolloutCacheSource::from_flags(e2e_defaults, is_ci_job, home_cache),
                    expected,
                    "e2e_defaults={e2e_defaults}, is_ci_job={is_ci_job}, home_cache={home_cache:?}"
                );
            }
        }

        #[test]
        fn rollout_precedence() -> buck2_error::Result<()> {
            let repo = ProjectRootTemp::new()?;
            repo.write_file(
                DOT_BUCKSETTINGS,
                "[log_download]\nlog_url = \"https://repo/\"\n",
            );
            let home = ProjectRootTemp::new()?;
            write_rollout(
                &home,
                rollout_toml("log_url = \"https://rollout/\"").as_bytes(),
            );
            let repo_root = repo.path().root().as_abs_path();
            let home_dir = home.path().root().as_abs_path();

            let settings = parse_settings_with_home(repo_root, Some(home_dir), &[])?;
            assert_eq!(
                settings
                    .daemon
                    .log_download
                    .log_url(&mut NoBuckconfig)?
                    .as_deref(),
                Some("https://rollout/")
            );

            home.write_file(
                DOT_BUCKSETTINGS_LOCAL,
                "[log_download]\nlog_url = \"https://home-local/\"\n",
            );
            let settings = parse_settings_with_home(repo_root, Some(home_dir), &[])?;
            assert_eq!(
                settings
                    .daemon
                    .log_download
                    .log_url(&mut NoBuckconfig)?
                    .as_deref(),
                Some("https://home-local/")
            );

            repo.write_file(
                DOT_BUCKSETTINGS_LOCAL,
                "[log_download]\nlog_url = \"https://repo-local/\"\n",
            );
            let settings = parse_settings_with_home(repo_root, Some(home_dir), &[])?;
            assert_eq!(
                settings
                    .daemon
                    .log_download
                    .log_url(&mut NoBuckconfig)?
                    .as_deref(),
                Some("https://repo-local/")
            );

            let settings_args = [table("[log_download]\nlog_url = \"https://command-line/\"")];
            let settings = parse_settings_with_home(repo_root, Some(home_dir), &settings_args)?;
            assert_eq!(
                settings
                    .daemon
                    .log_download
                    .log_url(&mut NoBuckconfig)?
                    .as_deref(),
                Some("https://command-line/")
            );
            Ok(())
        }

        /// The `log_url` an invocation in `isolation_dir` resolves, and the rollout cache it
        /// reports.
        fn rollout_log_url(
            home: &ProjectRootTemp,
            isolation_dir: &str,
        ) -> buck2_error::Result<(Option<String>, Option<SettingOrigin>)> {
            resolve_rollout_log_url(
                home,
                Some(FileName::new(isolation_dir).expect("The test isolation dir should be valid")),
            )
        }

        fn resolve_rollout_log_url(
            home: &ProjectRootTemp,
            isolation_dir: Option<&FileName>,
        ) -> buck2_error::Result<(Option<String>, Option<SettingOrigin>)> {
            resolve_rollout_log_url_with_cache(
                home,
                isolation_dir,
                HomeRolloutCache::PerIsolationDir,
            )
        }

        fn resolve_rollout_log_url_with_cache(
            home: &ProjectRootTemp,
            isolation_dir: Option<&FileName>,
            cache: HomeRolloutCache,
        ) -> buck2_error::Result<(Option<String>, Option<SettingOrigin>)> {
            let repo = ProjectRootTemp::new()?;
            repo.write_file(
                DOT_BUCKSETTINGS,
                &format!("[log_download]\nlog_url = \"{REPO_URL}\"\n"),
            );
            let resolved = resolve_settings_with_home_and_cache(
                repo.path().root().as_abs_path(),
                Some(home.path().root().as_abs_path()),
                isolation_dir,
                RolloutCacheSource::HomeOnly(cache),
                &[],
            )?;
            let origin = resolved
                .layers
                .iter()
                .find(|layer| matches!(layer.origin, SettingOrigin::Rollout(_)))
                .map(|layer| layer.origin.clone());
            Ok((
                resolved
                    .settings
                    .daemon
                    .log_download
                    .log_url(&mut NoBuckconfig)?,
                origin,
            ))
        }

        fn write_isolation_dir_rollout(home: &ProjectRootTemp, isolation_dir: &str, content: &str) {
            home.write_file(
                &buck2_wrapper_common::settings_rollouts_filename(isolation_dir),
                content,
            );
        }

        fn write_unidaemon_rollout(home: &ProjectRootTemp, content: &str) {
            home.write_file(
                &buck2_wrapper_common::unidaemon_settings_rollouts_filename(),
                content,
            );
        }

        #[test]
        fn isolation_dir_without_its_own_rollout_cache_reads_the_shared_one()
        -> buck2_error::Result<()> {
            let home = ProjectRootTemp::new()?;
            write_rollout(
                &home,
                rollout_toml("log_url = \"https://legacy/\"").as_bytes(),
            );
            write_isolation_dir_rollout(
                &home,
                "custom",
                &rollout_toml("log_url = \"https://custom/\""),
            );
            let home_dir = home.path().root().as_abs_path();

            assert_eq!(
                rollout_log_url(&home, "custom")?,
                (
                    Some("https://custom/".to_owned()),
                    Some(SettingOrigin::Rollout(
                        home_dir.join(".buck/bucksettings-rollouts/isolation-dirs/custom")
                    ))
                ),
                "an isolation dir with its own cache reads it"
            );
            for isolation_dir in ["v2", "other"] {
                assert_eq!(
                    rollout_log_url(&home, isolation_dir)?,
                    (
                        Some("https://legacy/".to_owned()),
                        Some(SettingOrigin::Rollout(rollout_path(&home)))
                    ),
                    "`{isolation_dir}` falls back to the legacy cache when both its own and unidaemon are absent"
                );
            }

            write_unidaemon_rollout(&home, &rollout_toml("log_url = \"https://unidaemon/\""));
            for isolation_dir in ["v2", "other"] {
                assert_eq!(
                    rollout_log_url(&home, isolation_dir)?,
                    (
                        Some("https://unidaemon/".to_owned()),
                        Some(SettingOrigin::Rollout(
                            home_dir.join(".buck/bucksettings-rollouts/unidaemon")
                        ))
                    ),
                    "`{isolation_dir}` falls back to the unidaemon cache before the legacy one"
                );
            }

            write_isolation_dir_rollout(&home, "v2", &rollout_toml("log_url = \"https://v2/\""));
            assert_eq!(
                rollout_log_url(&home, "v2")?.0.as_deref(),
                Some("https://v2/"),
                "the default isolation dir reads its own cache once it has one"
            );
            Ok(())
        }

        #[test]
        fn isolation_dir_with_its_own_rollout_cache_never_reads_the_shared_one()
        -> buck2_error::Result<()> {
            let home = ProjectRootTemp::new()?;
            write_rollout(
                &home,
                rollout_toml("log_url = \"https://legacy/\"").as_bytes(),
            );
            write_unidaemon_rollout(&home, &rollout_toml("log_url = \"https://unidaemon/\""));
            write_isolation_dir_rollout(&home, "empty", "");
            std::fs::create_dir(
                home.path()
                    .root()
                    .as_abs_path()
                    .join(buck2_wrapper_common::settings_rollouts_filename(
                        "unreadable",
                    ))
                    .as_path(),
            )
            .expect("Creating rollout test directory should succeed");

            for isolation_dir in ["empty", "unreadable"] {
                assert_eq!(
                    rollout_log_url(&home, isolation_dir)?.0.as_deref(),
                    Some(REPO_URL),
                    "`{isolation_dir}` has a cache of its own, so it must not read a shared one"
                );
            }
            Ok(())
        }

        #[test]
        fn without_an_isolation_dir_reads_only_the_shared_rollout_cache() -> buck2_error::Result<()>
        {
            let home = ProjectRootTemp::new()?;
            write_rollout(
                &home,
                rollout_toml("log_url = \"https://legacy/\"").as_bytes(),
            );
            write_isolation_dir_rollout(&home, "v2", &rollout_toml("log_url = \"https://v2/\""));

            assert_eq!(
                rollout_log_url(&home, "v2")?.0.as_deref(),
                Some("https://v2/")
            );
            assert_eq!(
                resolve_rollout_log_url(&home, None)?,
                (
                    Some("https://legacy/".to_owned()),
                    Some(SettingOrigin::Rollout(rollout_path(&home)))
                ),
                "without an isolation dir, a per-isolation-dir cache must not be read"
            );

            write_unidaemon_rollout(&home, &rollout_toml("log_url = \"https://unidaemon/\""));
            assert_eq!(
                resolve_rollout_log_url(&home, None)?,
                (
                    Some("https://unidaemon/".to_owned()),
                    Some(SettingOrigin::Rollout(
                        home.path()
                            .root()
                            .as_abs_path()
                            .join(".buck/bucksettings-rollouts/unidaemon")
                    ))
                ),
                "a shared daemon prefers the unidaemon cache over the legacy one"
            );

            write_unidaemon_rollout(&home, "");
            assert_eq!(
                resolve_rollout_log_url(&home, None)?.0.as_deref(),
                Some(REPO_URL),
                "an empty unidaemon cache must not fall back to the legacy one"
            );
            Ok(())
        }

        #[test]
        fn legacy_wrapper_reads_only_the_legacy_rollout_cache() -> buck2_error::Result<()> {
            let home = ProjectRootTemp::new()?;
            write_rollout(
                &home,
                rollout_toml("log_url = \"https://legacy/\"").as_bytes(),
            );
            write_unidaemon_rollout(&home, &rollout_toml("log_url = \"https://unidaemon/\""));
            write_isolation_dir_rollout(&home, "v2", &rollout_toml("log_url = \"https://v2/\""));

            let legacy_origin = Some(SettingOrigin::Rollout(rollout_path(&home)));
            for isolation_dir in [Some(default_isolation_dir()), None] {
                assert_eq!(
                    resolve_rollout_log_url_with_cache(
                        &home,
                        isolation_dir,
                        HomeRolloutCache::LegacyOnly,
                    )?,
                    (Some("https://legacy/".to_owned()), legacy_origin.clone()),
                    "a rolled-back wrapper must read the legacy cache instead of stale per-dir caches"
                );
            }

            std::fs::remove_file(rollout_path(&home).as_path())
                .expect("Removing the legacy rollout cache should succeed");
            for isolation_dir in [Some(default_isolation_dir()), None] {
                assert_eq!(
                    resolve_rollout_log_url_with_cache(
                        &home,
                        isolation_dir,
                        HomeRolloutCache::LegacyOnly,
                    )?,
                    (Some(REPO_URL.to_owned()), legacy_origin.clone()),
                    "a rolled-back wrapper must not read stale per-dir caches when the legacy cache is absent"
                );
            }
            Ok(())
        }

        #[test]
        fn home_rollout_cache_selects_legacy_only_for_older_wrappers() {
            let cases = [
                (None, None, HomeRolloutCache::PerIsolationDir),
                (None, Some("0"), HomeRolloutCache::PerIsolationDir),
                (Some("0"), None, HomeRolloutCache::PerIsolationDir),
                (Some("1"), Some("1"), HomeRolloutCache::PerIsolationDir),
                (Some("1"), None, HomeRolloutCache::LegacyOnly),
                (Some("1"), Some("0"), HomeRolloutCache::LegacyOnly),
            ];
            for (via_wrapper, isolation_dir_rollouts, expected) in cases {
                assert_eq!(
                    HomeRolloutCache::from_wrapper_env(
                        via_wrapper.map(OsStr::new),
                        isolation_dir_rollouts.map(OsStr::new),
                    ),
                    expected,
                    "BUCK2_WRAPPER={via_wrapper:?}, BUCK_WRAPPER_ISOLATION_DIR_ROLLOUTS={isolation_dir_rollouts:?}"
                );
            }
        }

        #[test]
        fn invalid_rollouts_fall_back_to_repo() -> buck2_error::Result<()> {
            let version = compiled_version("log_download");
            let cases = [
                ("invalid UTF-8", vec![0xff]),
                ("invalid TOML", b"= broken".to_vec()),
                (
                    "malformed selected version",
                    format!("[log_download]\n{version} = false").into_bytes(),
                ),
            ];

            for (label, content) in cases {
                let settings = settings_with_rollout(Some(&content))?;
                assert_eq!(
                    settings
                        .daemon
                        .log_download
                        .log_url(&mut NoBuckconfig)?
                        .as_deref(),
                    Some(REPO_URL),
                    "{label} must not affect other settings"
                );
            }
            Ok(())
        }

        #[test]
        fn unusable_rollout_keys_are_skipped_individually() -> buck2_error::Result<()> {
            let repo = ProjectRootTemp::new()?;
            repo.write_file(
                DOT_BUCKSETTINGS,
                &format!("[log_download]\nlog_url = \"{REPO_URL}\"\n"),
            );
            let home = ProjectRootTemp::new()?;
            write_rollout(
                &home,
                rollout_toml("log_url = \"https://rollout/\"\nnot_a_setting = true").as_bytes(),
            );
            let resolved = resolve_settings_with_home(
                repo.path().root().as_abs_path(),
                Some(home.path().root().as_abs_path()),
                Some(default_isolation_dir()),
                &[],
            )?;
            assert_eq!(
                resolved
                    .settings
                    .daemon
                    .log_download
                    .log_url(&mut NoBuckconfig)?
                    .as_deref(),
                Some("https://rollout/")
            );
            let rollout = resolved
                .layers
                .iter()
                .find(|layer| matches!(layer.origin, SettingOrigin::Rollout(_)))
                .expect("the rollout cache is reported");
            assert!(rollout.applied);
            assert_eq!(
                rollout.ignored,
                [IgnoredSetting::key(
                    "log_download",
                    "not_a_setting",
                    "unknown setting"
                )]
            );
            Ok(())
        }

        #[test]
        fn read_failure_falls_back_to_repo() -> buck2_error::Result<()> {
            let repo = ProjectRootTemp::new()?;
            repo.write_file(
                DOT_BUCKSETTINGS,
                &format!("[log_download]\nlog_url = \"{REPO_URL}\"\n"),
            );
            let home = ProjectRootTemp::new()?;
            std::fs::create_dir(rollout_path(&home).as_path())
                .expect("Creating rollout test directory should succeed");

            let settings = parse_settings_with_home(
                repo.path().root().as_abs_path(),
                Some(home.path().root().as_abs_path()),
                &[],
            )?;
            assert_eq!(
                settings
                    .daemon
                    .log_download
                    .log_url(&mut NoBuckconfig)?
                    .as_deref(),
                Some(REPO_URL)
            );
            Ok(())
        }

        fn settings_for(rollout: Option<&str>) -> buck2_error::Result<BuckSettings> {
            let repo = ProjectRootTemp::new()?;
            repo.write_file(
                DOT_BUCKSETTINGS,
                "[log_download]\nlog_url = \"https://repo/\"\n",
            );
            let home = ProjectRootTemp::new()?;
            if let Some(rollout) = rollout {
                write_rollout(&home, rollout.as_bytes());
            }
            home.write_file(
                DOT_BUCKSETTINGS_LOCAL,
                "[log_download]\nlog_use_manifold = true\n",
            );
            parse_settings_with_home(
                repo.path().root().as_abs_path(),
                Some(home.path().root().as_abs_path()),
                &[],
            )
        }

        #[test]
        fn rollout_value_changes_daemon_settings() -> buck2_error::Result<()> {
            let before = settings_for(Some(&rollout_toml("log_url = \"https://before/\"")))?;
            let after = settings_for(Some(&rollout_toml("log_url = \"https://after/\"")))?;
            assert!(!after.daemon.changes_from(&before.daemon).is_empty());
            Ok(())
        }

        #[test]
        fn hydration_rollout_scopes_idle_page_out() -> buck2_error::Result<()> {
            let settings = settings_for(Some(&hydration_rollout_toml(
                "enable_paging = true\npage_out_on_idle = true\npage_out_on_idle_isolation_dir_scope = \"non_default\"",
            )))?;
            let hydration = &settings.daemon.hydration;
            assert!(hydration.enable_paging());
            assert!(hydration.page_out_on_idle());
            assert!(!hydration.page_out_on_idle_applies_to_isolation_dir(
                FileName::new("v2").expect("The default isolation dir should be valid")
            ));
            assert!(hydration.page_out_on_idle_applies_to_isolation_dir(
                FileName::new("custom").expect("The test isolation dir should be valid")
            ));
            Ok(())
        }

        #[test]
        fn older_agent_interactive_stanza_applies() -> buck2_error::Result<()> {
            // A stanza for an older version keeps applying; the guards keep
            // needing their own switch on top of the master one.
            let settings = settings_with_rollout(Some(b"[agent_interactive.0]\nenabled = true"))?;
            let guards = &settings.invocation.agent_interactive;
            assert!(guards.enabled());
            assert!(!guards.killall_enabled());
            assert!(!guards.clean_enabled());
            Ok(())
        }

        #[test]
        fn recursive_pattern_rollout_preserves_existing_guards() -> buck2_error::Result<()> {
            for enabled in [false, true] {
                let rollout = format!(
                    "[agent_interactive.1]\nenabled = true\nclean_enabled = true\n\
                     [agent_recursive_patterns.0]\nenabled = {enabled}"
                );
                let settings = settings_with_rollout(Some(rollout.as_bytes()))?;
                assert!(settings.invocation.agent_interactive.clean_enabled());
                assert_eq!(
                    settings.invocation.agent_recursive_patterns.enabled(),
                    enabled
                );
            }
            Ok(())
        }

        #[test]
        fn agent_build_rollout_preserves_existing_guards() -> buck2_error::Result<()> {
            for enabled in [false, true] {
                let rollout = format!(
                    "[agent_interactive.1]\nenabled = true\nclean_enabled = true\n\
                     [agent_build.0]\nenabled = {enabled}"
                );
                let settings = settings_with_rollout(Some(rollout.as_bytes()))?;
                assert!(settings.invocation.agent_interactive.clean_enabled());
                assert_eq!(settings.invocation.agent_build.enabled(), enabled);
            }
            Ok(())
        }
    }

    #[cfg(not(fbcode_build))]
    #[test]
    fn test_oss_ignores_rollout_file() -> buck2_error::Result<()> {
        let repo = ProjectRootTemp::new()?;
        let home = ProjectRootTemp::new()?;
        home.write_file(
            buck2_wrapper_common::SETTINGS_ROLLOUTS_FILENAME,
            "[log_download.0]\nlog_url = \"https://rollout/\"",
        );
        let settings = parse_settings_with_home(
            repo.path().root().as_abs_path(),
            Some(home.path().root().as_abs_path()),
            &[],
        )?;
        assert_eq!(
            settings
                .daemon
                .log_download
                .log_url(&mut NoBuckconfig)?
                .as_deref(),
            None
        );
        Ok(())
    }

    #[test]
    fn test_parse_table_missing_file() -> buck2_error::Result<()> {
        let fs = ProjectRootTemp::new()?;
        let path = fs.path().root().as_abs_path().join(".bucksettings.toml");
        assert_eq!(parse_table(&path)?, None);
        Ok(())
    }

    #[test]
    fn test_parse_table_invalid_format() -> buck2_error::Result<()> {
        let fs = ProjectRootTemp::new()?;
        let path = fs.path().root().as_abs_path().join(".bucksettings.toml");
        fs.write_file(".bucksettings.toml", "= broken");
        assert!(parse_table(&path).is_err());
        Ok(())
    }

    #[test]
    fn test_parse_table() -> buck2_error::Result<()> {
        let fs = ProjectRootTemp::new()?;
        let path = fs.path().root().as_abs_path().join(".bucksettings.toml");

        fs.write_file(".bucksettings.toml", "");
        assert_eq!(parse_table(&path)?, Some(toml::Table::new()));

        let sectioned = "[test_section]\ntest_flag = true\ntest_value = \"x\"";
        fs.write_file(".bucksettings.toml", sectioned);
        assert_eq!(parse_table(&path)?, Some(table(sectioned)));

        Ok(())
    }

    #[test]
    fn test_merge() {
        let merged = merge_layers(vec![
            SettingsLayer::setting_flag(table("a = 1\nb = 2\n[s]\nx = 1\ny = 2")),
            SettingsLayer::setting_flag(table("b = 3\nc = 4\n[s]\ny = 3")),
        ]);
        assert_eq!(
            merged.into_table(),
            table("a = 1\nb = 3\nc = 4\n[s]\nx = 1\ny = 3")
        );
    }

    #[test]
    fn test_layer_sources_and_winning_origins() -> buck2_error::Result<()> {
        let repo = ProjectRootTemp::new()?;
        repo.write_file(".bucksettings.toml", "[test_section]\ntest_flag = true");
        repo.write_file(
            ".bucksettings.local.toml",
            "[test_section]\ntest_flag = false",
        );
        let home = ProjectRootTemp::new()?;
        home.write_file(
            ".bucksettings.local.toml",
            "[test_section]\ntest_value = \"home\"",
        );
        let rollout_path = home
            .path()
            .root()
            .as_abs_path()
            .join(buck2_wrapper_common::SETTINGS_ROLLOUTS_FILENAME);

        let (mut layers, reports) = parse_layers(
            repo.path().root().as_abs_path(),
            Some(home.path().root().as_abs_path()),
            RolloutLayer {
                origin: Some(SettingOrigin::Rollout(rollout_path.clone())),
                layer: Some(SettingsLayer::new(
                    SettingOrigin::Rollout(rollout_path.clone()),
                    table("[test_section]\ntest_value = \"rollout\""),
                )),
                ignored: Vec::new(),
            },
        )?;
        let repository =
            SettingOrigin::Repository(repo.path().root().as_abs_path().join(DOT_BUCKSETTINGS));
        assert_eq!(
            reports[0],
            SettingsLayerReport {
                origin: repository.clone(),
                applied: true,
                ignored: Vec::new(),
            }
        );
        // The rollout cache is only a layer in Meta-internal builds.
        if cfg!(fbcode_build) {
            assert_eq!(
                reports[1],
                SettingsLayerReport {
                    origin: SettingOrigin::Rollout(rollout_path.clone()),
                    applied: true,
                    ignored: Vec::new(),
                }
            );
        }
        assert!(reports.iter().any(|report| {
            matches!(report.origin, SettingOrigin::HomeLocal(_)) && report.applied
        }));
        assert!(reports.iter().any(|report| {
            matches!(report.origin, SettingOrigin::RepoLocal(_)) && report.applied
        }));
        assert_eq!(layers[0].provenance.as_ref(), &repository);
        assert_eq!(layers[0].provenance.setting_source(), SettingSource::Base);
        assert_eq!(
            layers[1].provenance.as_ref(),
            &SettingOrigin::Rollout(rollout_path)
        );
        assert_eq!(
            layers[1].provenance.setting_source(),
            SettingSource::Rollout
        );
        assert_eq!(
            layers[2].provenance.as_ref(),
            &SettingOrigin::HomeLocal(
                home.path()
                    .root()
                    .as_abs_path()
                    .join(".bucksettings.local.toml")
            )
        );
        assert_eq!(
            layers[3].provenance.as_ref(),
            &SettingOrigin::RepoLocal(
                repo.path()
                    .root()
                    .as_abs_path()
                    .join(".bucksettings.local.toml")
            )
        );
        layers.push(SettingsLayer::setting_flag(table(
            "[test_section]\ntest_flag = true",
        )));

        let merged = merge_layers(layers);
        assert_eq!(
            merged.provenance(SettingKeyRef {
                section: "test_section",
                name: "test_flag",
            }),
            Some(&SettingOrigin::CommandLine)
        );
        assert_eq!(
            merged
                .provenance(SettingKeyRef {
                    section: "test_section",
                    name: "test_flag",
                })
                .map(SettingOrigin::setting_source),
            Some(SettingSource::Override(OverrideSource::CommandLine))
        );
        assert_eq!(
            merged
                .provenance(SettingKeyRef {
                    section: "test_section",
                    name: "test_value",
                })
                .map(SettingOrigin::setting_source),
            Some(SettingSource::Override(OverrideSource::HomeLocalSettings))
        );
        assert_eq!(
            merged.provenance(SettingKeyRef {
                section: "test_section",
                name: "test_value",
            }),
            Some(&SettingOrigin::HomeLocal(
                home.path()
                    .root()
                    .as_abs_path()
                    .join(".bucksettings.local.toml")
            ))
        );
        Ok(())
    }

    // Internal-only policy: open source builds skip the override check.
    #[cfg(fbcode_build)]
    #[test]
    fn test_rejects_disallowed_home_and_repo_local_settings_overrides() {
        let local = ProjectRootTemp::new().unwrap();
        let path = local
            .path()
            .root()
            .as_abs_path()
            .join(".bucksettings.local.toml");

        let home_error = resolve_with_metadata::<TestBuckSettingsData>(
            vec![SettingsLayer::new(
                SettingOrigin::HomeLocal(path.clone()),
                table("[test_section]\ntest_flag = true"),
            )],
            &[TEST_FLAG_METADATA],
        )
        .unwrap_err();
        assert_eq!(
            home_error.to_string(),
            format!(
                "Buck setting `test_section.test_flag` cannot be overridden from home local settings file `{}`",
                path.display()
            )
        );

        let repo_error = resolve_with_metadata::<TestBuckSettingsData>(
            vec![SettingsLayer::new(
                SettingOrigin::RepoLocal(path.clone()),
                table("[test_section]\ntest_flag = true"),
            )],
            &[TEST_FLAG_METADATA],
        )
        .unwrap_err();
        assert_eq!(
            repo_error.to_string(),
            format!(
                "Buck setting `test_section.test_flag` cannot be overridden from repository local settings file `{}`",
                path.display()
            )
        );
    }

    // Internal-only policy: open source builds skip the override check.
    #[cfg(fbcode_build)]
    #[test]
    fn test_home_local_and_repo_local_policies_are_independent() -> buck2_error::Result<()> {
        const HOME_ONLY: &[SettingKeyMetadata] = &[SettingKeyMetadata::for_test(
            "test_flag",
            &[OverrideSource::HomeLocalSettings],
        )];
        const REPO_LOCAL_ONLY: &[SettingKeyMetadata] = &[SettingKeyMetadata::for_test(
            "test_flag",
            &[OverrideSource::RepoLocalSettings],
        )];

        let home = ProjectRootTemp::new()?;
        let home_path = home
            .path()
            .root()
            .as_abs_path()
            .join(".bucksettings.local.toml");
        let repo = ProjectRootTemp::new()?;
        let repo_path = repo
            .path()
            .root()
            .as_abs_path()
            .join(".bucksettings.local.toml");

        let from_home = resolve_with_metadata::<TestBuckSettingsData>(
            vec![SettingsLayer::new(
                SettingOrigin::HomeLocal(home_path.clone()),
                table("[test_section]\ntest_flag = true"),
            )],
            HOME_ONLY,
        )?;
        assert_eq!(from_home.test_section.unwrap().test_flag, Some(true));

        let repo_rejected = resolve_with_metadata::<TestBuckSettingsData>(
            vec![SettingsLayer::new(
                SettingOrigin::RepoLocal(repo_path.clone()),
                table("[test_section]\ntest_flag = true"),
            )],
            HOME_ONLY,
        )
        .unwrap_err();
        assert_eq!(
            repo_rejected.to_string(),
            format!(
                "Buck setting `test_section.test_flag` cannot be overridden from repository local settings file `{}`",
                repo_path.display()
            )
        );

        let from_repo = resolve_with_metadata::<TestBuckSettingsData>(
            vec![SettingsLayer::new(
                SettingOrigin::RepoLocal(repo_path),
                table("[test_section]\ntest_flag = true"),
            )],
            REPO_LOCAL_ONLY,
        )?;
        assert_eq!(from_repo.test_section.unwrap().test_flag, Some(true));

        let home_rejected = resolve_with_metadata::<TestBuckSettingsData>(
            vec![SettingsLayer::new(
                SettingOrigin::HomeLocal(home_path.clone()),
                table("[test_section]\ntest_flag = true"),
            )],
            REPO_LOCAL_ONLY,
        )
        .unwrap_err();
        assert_eq!(
            home_rejected.to_string(),
            format!(
                "Buck setting `test_section.test_flag` cannot be overridden from home local settings file `{}`",
                home_path.display()
            )
        );
        Ok(())
    }

    // Internal-only policy: open source builds skip the override check.
    #[cfg(fbcode_build)]
    #[test]
    fn test_rejects_disallowed_command_line_override() {
        let error = resolve_with_metadata::<TestBuckSettingsData>(
            vec![SettingsLayer::setting_flag(table(
                "[test_section]\ntest_flag = true",
            ))],
            TEST_FLAG_NOT_OVERRIDABLE,
        )
        .unwrap_err();
        assert_eq!(
            error.to_string(),
            "Buck setting `test_section.test_flag` cannot be overridden from `--setting`"
        );
    }

    #[test]
    fn test_rollout_bypasses_override_policy() -> buck2_error::Result<()> {
        let home = ProjectRootTemp::new()?;
        let resolved = resolve_with_metadata::<TestBuckSettingsData>(
            vec![SettingsLayer::new(
                SettingOrigin::Rollout(
                    home.path()
                        .root()
                        .as_abs_path()
                        .join(buck2_wrapper_common::SETTINGS_ROLLOUTS_FILENAME),
                ),
                table("[test_section]\ntest_flag = true"),
            )],
            TEST_FLAG_NOT_OVERRIDABLE,
        )?;
        assert_eq!(resolved.test_section.unwrap().test_flag, Some(true));
        Ok(())
    }

    #[cfg(not(fbcode_build))]
    #[test]
    fn test_oss_overrides_bypass_policy() -> buck2_error::Result<()> {
        let local = ProjectRootTemp::new()?;
        let resolved = resolve_with_metadata::<TestBuckSettingsData>(
            vec![
                SettingsLayer::new(
                    SettingOrigin::HomeLocal(
                        local
                            .path()
                            .root()
                            .as_abs_path()
                            .join(".bucksettings.local.toml"),
                    ),
                    table("[test_section]\ntest_flag = false"),
                ),
                SettingsLayer::setting_flag(table("[test_section]\ntest_flag = true")),
            ],
            TEST_FLAG_NOT_OVERRIDABLE,
        )?;
        assert_eq!(resolved.test_section.unwrap().test_flag, Some(true));
        Ok(())
    }

    #[test]
    fn test_top_level_keys_are_rejected() {
        let error = resolve_setting_flags(vec![table("log_use_manifold = false")]).unwrap_err();
        assert!(error.to_string().contains("log_use_manifold"), "{error}");
    }

    #[test]
    fn test_repo_root_settings_always_valid() -> buck2_error::Result<()> {
        let repo = ProjectRootTemp::new()?;
        let base = resolve_with_metadata::<TestBuckSettingsData>(
            vec![SettingsLayer::new(
                SettingOrigin::Repository(
                    repo.path().root().as_abs_path().join(".bucksettings.toml"),
                ),
                table("[test_section]\ntest_flag = true"),
            )],
            &[TEST_FLAG_METADATA],
        )?;
        assert_eq!(base.test_section.unwrap().test_flag, Some(true));

        Ok(())
    }

    // Internal-only policy: open source builds skip the override check.
    #[cfg(fbcode_build)]
    #[test]
    fn test_overridden_disallowed_source_is_rejected() {
        let home = ProjectRootTemp::new().unwrap();
        let home_path = home
            .path()
            .root()
            .as_abs_path()
            .join(".bucksettings.local.toml");
        let error = resolve_with_metadata::<TestBuckSettingsData>(
            vec![
                SettingsLayer::new(
                    SettingOrigin::HomeLocal(home_path.clone()),
                    table("[test_section]\ntest_flag = false"),
                ),
                SettingsLayer::setting_flag(table("[test_section]\ntest_flag = true")),
            ],
            &[TEST_FLAG_METADATA],
        )
        .unwrap_err();
        assert_eq!(
            error.to_string(),
            format!(
                "Buck setting `test_section.test_flag` cannot be overridden from home local settings file `{}`",
                home_path.display()
            )
        );

        const REPO_LOCAL_ONLY: &[SettingKeyMetadata] = &[SettingKeyMetadata::for_test(
            "test_flag",
            &[OverrideSource::RepoLocalSettings],
        )];
        let repo = ProjectRootTemp::new().unwrap();
        let repo_path = repo
            .path()
            .root()
            .as_abs_path()
            .join(".bucksettings.local.toml");
        let error = resolve_with_metadata::<TestBuckSettingsData>(
            vec![
                SettingsLayer::new(
                    SettingOrigin::HomeLocal(home_path.clone()),
                    table("[test_section]\ntest_flag = false"),
                ),
                SettingsLayer::new(
                    SettingOrigin::RepoLocal(repo_path),
                    table("[test_section]\ntest_flag = true"),
                ),
            ],
            REPO_LOCAL_ONLY,
        )
        .unwrap_err();
        assert_eq!(
            error.to_string(),
            format!(
                "Buck setting `test_section.test_flag` cannot be overridden from home local settings file `{}`",
                home_path.display()
            )
        );
    }

    #[test]
    fn test_overridden_invalid_type_is_ignored() -> buck2_error::Result<()> {
        let resolved = resolve_with_metadata::<TestBuckSettingsData>(
            vec![
                SettingsLayer::setting_flag(table("[test_section]\ntest_flag = \"invalid\"")),
                SettingsLayer::setting_flag(table("[test_section]\ntest_flag = true")),
            ],
            &[TEST_FLAG_METADATA],
        )?;
        assert_eq!(resolved.test_section.unwrap().test_flag, Some(true));
        Ok(())
    }

    #[test]
    fn test_unknown_key_uses_deserialization_error() {
        let error = resolve_setting_flags(vec![table("nonexistent = true")]).unwrap_err();
        assert!(error.to_string().contains("unknown field"));

        for content in [
            "[probe]\nnonexistent = true",
            "[probe]\ndiffering_default = \"invalid\"",
        ] {
            let error = resolve_with_sections::<ProbeSettingsData>(
                vec![SettingsLayer::setting_flag(table(content))],
                &[ProbeSection::METADATA],
            )
            .unwrap_err();
            assert!(
                error.to_string().contains("unknown field")
                    || error.to_string().contains("invalid type"),
                "{error}"
            );
        }
    }

    #[test]
    fn test_home_local_override_repo() -> buck2_error::Result<()> {
        let resolved = resolve_from_files_and_args(
            &[(
                ".bucksettings.toml",
                "[test_section]\ntest_flag = true\ntest_value = \"repo\"",
            )],
            &[(
                ".bucksettings.local.toml",
                "[test_section]\ntest_flag = false",
            )],
            &[],
        )?;
        assert_eq!(
            resolved,
            TestBuckSettingsData {
                test_section: Some(TestSection {
                    test_flag: Some(false),
                    test_value: Some("repo".to_owned()),
                }),
            }
        );
        Ok(())
    }

    #[test]
    fn test_repo_local_overrides_home_local_and_repo_root() -> buck2_error::Result<()> {
        let resolved = resolve_from_files_and_args(
            &[
                (".bucksettings.toml", "[test_section]\ntest_flag = true"),
                (
                    ".bucksettings.local.toml",
                    "[test_section]\ntest_flag = false\ntest_value = \"repo_local\"",
                ),
            ],
            &[(
                ".bucksettings.local.toml",
                "[test_section]\ntest_value = \"home_local\"",
            )],
            &[],
        )?;
        assert_eq!(
            resolved,
            TestBuckSettingsData {
                test_section: Some(TestSection {
                    test_flag: Some(false),
                    test_value: Some("repo_local".to_owned()),
                }),
            }
        );
        Ok(())
    }

    #[test]
    fn test_settings_args_override_all() -> buck2_error::Result<()> {
        let resolved = resolve_from_files_and_args(
            &[
                (
                    ".bucksettings.toml",
                    "[test_section]\ntest_value = \"repo\"",
                ),
                (
                    ".bucksettings.local.toml",
                    "[test_section]\ntest_value = \"repo_local\"",
                ),
            ],
            &[(
                ".bucksettings.local.toml",
                "[test_section]\ntest_value = \"home_local\"",
            )],
            &["test_section.test_value=command_line"],
        )?;
        assert_eq!(
            resolved.test_section,
            Some(TestSection {
                test_flag: None,
                test_value: Some("command_line".to_owned()),
            })
        );
        Ok(())
    }

    #[test]
    fn test_settings_args_ordering() -> buck2_error::Result<()> {
        let resolved = resolve_from_files_and_args(
            &[],
            &[],
            &[
                "test_section.test_flag=false",
                "test_section.test_flag=true",
            ],
        )?;
        assert_eq!(
            resolved.test_section,
            Some(TestSection {
                test_flag: Some(true),
                test_value: None,
            })
        );
        Ok(())
    }
}

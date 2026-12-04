/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

use std::future::Future;
use std::sync::Arc;

use buck2_core::cells::name::CellName;
use buck2_core::deprecation;
use buck2_fs::paths::file_name::FileNameBuf;
use dice::CancellationContext;
use dice::DiceComputations;
use dice::EqualityBehavior;
use dice::Key;
use dice::OkPagableValueSerialize;
use dice::ValueSerialize;
use dupe::ResultDupedErrExt;
use pagable::Pagable;
use pagable::pagable_typetag;

use crate::legacy_configs::dice::HasLegacyConfigs;
use crate::legacy_configs::key::BuckconfigKeyRef;
use crate::legacy_configs::view::LegacyBuckConfigView;

const DEFAULT_BUILDFILES: &[&str] = &["BUCK.v2", "BUCK"];

#[derive(Debug, buck2_error::Error)]
#[buck2(tag = Input)]
enum BuildfileNameError {
    #[error(
        "Buckconfig `buildfile.name_v2` is deprecated, set `buildfile.name` to the same value instead"
    )]
    NameV2Deprecated,
}

/// The names a build file of the cell may have, most preferred first: `buildfile.name_v2` if it
/// is set, else `buildfile.name`, else the default.
pub fn parse_buildfile_name(
    mut config: impl LegacyBuckConfigView,
) -> buck2_error::Result<Vec<FileNameBuf>> {
    let configured = match config.parse_list::<String>(BuckconfigKeyRef {
        section: "buildfile",
        property: "name_v2",
    })? {
        Some(names) => {
            deprecation!(
                "buildfile_name_v_two",
                BuildfileNameError::NameV2Deprecated.into(),
                owner: "drollman",
                started: "2026-11-23",
            );
            Some(names)
        }
        None => config.parse_list::<String>(BuckconfigKeyRef {
            section: "buildfile",
            property: "name",
        })?,
    };
    let mut base = match configured {
        Some(names) => names
            .into_iter()
            .map(FileNameBuf::try_from)
            .collect::<Result<Vec<_>, _>>()?,
        None => DEFAULT_BUILDFILES
            .iter()
            .map(|&n| FileNameBuf::try_from(n.to_owned()).unwrap())
            .collect(),
    };

    if let Some(buildfile) = config.parse::<String>(BuckconfigKeyRef {
        section: "buildfile",
        property: "extra_for_test",
    })? {
        base.push(FileNameBuf::try_from(buildfile)?);
    }

    Ok(base)
}

pub trait HasBuildfiles<'d> {
    fn get_buildfiles(
        &mut self,
        cell: CellName,
    ) -> impl Future<Output = buck2_error::Result<&'d Arc<[FileNameBuf]>>>;
}

#[derive(
    Clone,
    derive_more::Display,
    Debug,
    Hash,
    Eq,
    PartialEq,
    allocative::Allocative,
    Pagable
)]
#[display("BuildfilesKey({})", self.0)]
#[pagable_typetag(dice::DiceKeyDyn)]
struct BuildfilesKey(CellName);

#[async_trait::async_trait]
impl Key for BuildfilesKey {
    type Value = buck2_error::Result<Arc<[FileNameBuf]>>;

    async fn compute(
        &self,
        ctx: &mut DiceComputations,
        _cancellations: &CancellationContext,
    ) -> Self::Value {
        let config = ctx.get_legacy_config_on_dice(self.0).await?;
        Ok(parse_buildfile_name(config.view(ctx))?.into())
    }

    fn equality_behavior() -> EqualityBehavior<Self::Value> {
        EqualityBehavior::Compare(|x, y| match (x, y) {
            (Ok(x), Ok(y)) => x == y,
            _ => false,
        })
    }

    fn value_serialize() -> impl ValueSerialize<Value = Self::Value> {
        OkPagableValueSerialize::<Self::Value>::new()
    }
}

impl<'d> HasBuildfiles<'d> for DiceComputations<'d> {
    async fn get_buildfiles(
        &mut self,
        cell: CellName,
    ) -> buck2_error::Result<&'d Arc<[FileNameBuf]>> {
        self.compute(&BuildfilesKey(cell))
            .await?
            .as_ref()
            .duped_err()
    }
}

#[cfg(test)]
mod tests {
    use buck2_core::cells::name::CellName;
    use indoc::indoc;

    use crate::buildfiles::parse_buildfile_name;
    use crate::legacy_configs::cells::BuckConfigBasedCells;
    use crate::legacy_configs::configs::testing::TestConfigParserFileOps;

    #[tokio::test]
    async fn test_buildfiles() -> buck2_error::Result<()> {
        let mut file_ops = TestConfigParserFileOps::new(&[
            (
                ".buckconfig",
                indoc!(
                    r#"
                            [cells]
                                root = .
                                other = other/
                                third_party = third_party/
                        "#
                ),
            ),
            (
                "other/.buckconfig",
                indoc!(
                    r#"
                            [cells]
                                other = .
                            [buildfile]
                                name = TARGETS,BUCK
                                extra_for_test = TARGETS.test
                        "#
                ),
            ),
            (
                "third_party/.buckconfig",
                indoc!(
                    r#"
                            [cells]
                                third_party = .
                            [buildfile]
                                name_v2 = OKAY
                                name = OKAY_v1
                        "#
                ),
            ),
        ])?;

        let cells = BuckConfigBasedCells::testing_parse_with_file_ops(&mut file_ops, &[]).await?;

        let config = cells
            .parse_single_cell_with_file_ops(CellName::testing_new("root"), &mut file_ops)
            .await?;
        assert_eq!(
            vec!["BUCK.v2", "BUCK"],
            parse_buildfile_name(&config)?
                .iter()
                .map(|f| f.as_str())
                .collect::<Vec<_>>(),
        );

        let config = cells
            .parse_single_cell_with_file_ops(CellName::testing_new("other"), &mut file_ops)
            .await?;
        assert_eq!(
            vec!["TARGETS", "BUCK", "TARGETS.test"],
            parse_buildfile_name(&config)?
                .iter()
                .map(|f| f.as_str())
                .collect::<Vec<_>>(),
        );

        let config = cells
            .parse_single_cell_with_file_ops(CellName::testing_new("third_party"), &mut file_ops)
            .await?;
        assert_eq!(
            vec!["OKAY"],
            parse_buildfile_name(&config)?
                .iter()
                .map(|f| f.as_str())
                .collect::<Vec<_>>(),
        );

        Ok(())
    }
}

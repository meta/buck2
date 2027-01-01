/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

//! A synthetic section for tests of the settings machinery itself.
//!
//! The section isn't listed in `buck_settings!`, so it can't reach production
//! metadata, docs, reports or rollouts. Its keys deliberately cover the
//! declaration combinations that few real keys use. Tests in this module own
//! the generated accessors and metadata, while tests of private parser or
//! renderer behavior stay in the module that implements that behavior.

use buck2_settings_derive::buck_settings_section;
use serde::Deserialize;

/// A section that exists only to exercise generated settings behavior.
#[buck_settings_section(name = "probe", version = 7, scope = invocation)]
pub(crate) struct ProbeSection {
    /// A flag whose internal and open source defaults differ.
    #[setting(
        internal_default = true,
        oss_default = false,
        overridable_in(CommandLine, HomeLocalSettings, RepoLocalSettings)
    )]
    differing_default: Option<bool>,
    /// A value with an internal default and no open source default.
    #[setting(internal_default = "internal".to_owned(), overridable_in())]
    internal_only: Option<String>,
    /// A value that stays unset when no layer sets it.
    #[setting(overridable_in(CommandLine))]
    no_default: Option<u64>,
    /// A scalar that falls back to buckconfig before taking its default.
    #[setting(
        buckconfig_fallback = "probe.scalar",
        internal_default = 3,
        oss_default = 3,
        overridable_in(CommandLine, HomeLocalSettings, RepoLocalSettings)
    )]
    scalar_fallback: Option<u64>,
    /// A list that falls back to a comma-separated buckconfig value.
    #[setting(
        buckconfig_fallback = "probe.list",
        internal_default = vec!["default".to_owned()],
        oss_default = vec!["default".to_owned()],
        overridable_in(CommandLine, HomeLocalSettings, RepoLocalSettings)
    )]
    list_fallback: Option<Vec<String>>,
    /// A fallback that only open source builds read.
    #[setting(
        oss_buckconfig_fallback = "probe.oss_only",
        internal_default = false,
        oss_default = false,
        overridable_in(CommandLine, HomeLocalSettings, RepoLocalSettings)
    )]
    oss_fallback: Option<bool>,
    /// A flag whose generated accessor has a different name.
    #[setting(
        internal_default = false,
        oss_default = false,
        overridable_in(HomeLocalSettings, RepoLocalSettings),
        accessor = renamed_switch
    )]
    renamed: Option<bool>,
}

/// The flat wrapper the parser deserializes the synthetic section through.
#[derive(Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct ProbeSettingsData {
    pub(crate) probe: ProbeSection,
}

#[cfg(test)]
mod tests {
    use serde_json::Value;
    use serde_json::json;

    use super::*;
    use crate::buckconfig::BuckconfigSource;
    use crate::buckconfig::NoBuckconfig;
    use crate::metadata::BuckconfigFallback;
    use crate::metadata::OverrideSource;
    use crate::metadata::SectionScope;
    use crate::metadata::SettingsSection;

    struct Buckconfig(Vec<(&'static str, &'static str)>);

    impl BuckconfigSource for Buckconfig {
        fn get(&mut self, section: &str, property: &str) -> buck2_error::Result<Option<String>> {
            let key = format!("{section}.{property}");
            Ok(self
                .0
                .iter()
                .find(|(name, _)| *name == key)
                .map(|(_, value)| (*value).to_owned()))
        }
    }

    fn probe(value: Value) -> ProbeSection {
        serde_json::from_value(value).expect("the probe fixture should deserialize")
    }

    #[test]
    fn generated_defaults_follow_the_build_and_declaration() {
        let unset = ProbeSection::default();
        assert_eq!(unset.differing_default(), cfg!(fbcode_build));
        assert_eq!(
            unset.internal_only().as_deref(),
            cfg!(fbcode_build).then_some("internal")
        );
        assert_eq!(unset.no_default(), None);
        assert!(!unset.renamed_switch());

        let set = probe(json!({
            "differing_default": false,
            "internal_only": "set",
            "no_default": 9,
            "renamed": true,
        }));
        assert!(!set.differing_default());
        assert_eq!(set.internal_only().as_deref(), Some("set"));
        assert_eq!(set.no_default(), Some(9));
        assert!(set.renamed_switch());
    }

    #[test]
    fn setting_beats_buckconfig_which_beats_the_default() -> buck2_error::Result<()> {
        let unset = ProbeSection::default();
        assert_eq!(unset.scalar_fallback(&mut NoBuckconfig)?, 3);
        assert_eq!(
            unset.list_fallback(&mut NoBuckconfig)?,
            ["default".to_owned()]
        );

        let mut buckconfig = Buckconfig(vec![
            ("probe.scalar", "5"),
            ("probe.list", "a, b"),
            ("probe.oss_only", "true"),
        ]);
        assert_eq!(unset.scalar_fallback(&mut buckconfig)?, 5);
        assert_eq!(
            unset.list_fallback(&mut buckconfig)?,
            ["a".to_owned(), " b".to_owned()]
        );
        assert_eq!(unset.oss_fallback(&mut buckconfig)?, !cfg!(fbcode_build));

        let set = probe(json!({
            "scalar_fallback": 8,
            "list_fallback": ["set"],
            "oss_fallback": false,
        }));
        assert_eq!(set.scalar_fallback(&mut buckconfig)?, 8);
        assert_eq!(set.list_fallback(&mut buckconfig)?, ["set".to_owned()]);
        assert!(!set.oss_fallback(&mut buckconfig)?);

        let mut invalid = Buckconfig(vec![("probe.scalar", "many")]);
        let error = unset.scalar_fallback(&mut invalid).unwrap_err();
        assert!(error.to_string().contains("probe.scalar"), "{error}");
        Ok(())
    }

    #[test]
    fn generated_metadata_and_values_describe_the_declaration() -> buck2_error::Result<()> {
        let metadata = ProbeSection::METADATA;
        assert_eq!(metadata.section_name, "probe");
        assert_eq!(metadata.section_version, 7);
        assert_eq!(metadata.scope, SectionScope::Invocation);
        assert_eq!(
            metadata.doc,
            "A section that exists only to exercise generated settings behavior."
        );

        let differing = &metadata.settings[0];
        assert_eq!(differing.name, "differing_default");
        assert_eq!(differing.type_name, "bool");
        assert_eq!((differing.internal_default)(), Some(json!(true)));
        assert_eq!((differing.oss_default)(), Some(json!(false)));
        assert_eq!(
            differing.overridable_in,
            [
                OverrideSource::CommandLine,
                OverrideSource::HomeLocalSettings,
                OverrideSource::RepoLocalSettings,
            ]
        );

        let list = &metadata.settings[4];
        assert_eq!(list.type_name, "Vec<String>");
        assert_eq!((list.internal_default)(), Some(json!(["default"])));
        assert_eq!(
            list.buckconfig_fallback,
            Some(BuckconfigFallback {
                key: "probe.list",
                oss_only: false,
            })
        );
        assert!(metadata.settings[1].overridable_in.is_empty());
        assert_eq!((metadata.settings[1].oss_default)(), None);
        assert_eq!(
            metadata.settings[6].overridable_in,
            [
                OverrideSource::HomeLocalSettings,
                OverrideSource::RepoLocalSettings,
            ]
        );

        let values = probe(json!({"scalar_fallback": 8})).values(&mut Buckconfig(vec![
            ("probe.scalar", "5"),
            ("probe.list", "a,b"),
        ]))?;
        let scalar = &values[3];
        assert_eq!(scalar.name, "scalar_fallback");
        assert_eq!(scalar.set, json!(8));
        assert_eq!(scalar.resolved, json!(8));
        assert!(!scalar.from_buckconfig);
        let list = &values[4];
        assert_eq!(list.set, Value::Null);
        assert_eq!(list.resolved, json!(["a", "b"]));
        assert!(list.from_buckconfig);
        Ok(())
    }
}

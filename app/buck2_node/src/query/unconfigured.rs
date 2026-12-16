/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

use std::borrow::Cow;

use buck2_core::build_file_path::BuildFilePath;
use buck2_core::cells::cell_path::CellPath;
use buck2_core::target::label::label::TargetLabel;
use buck2_query::query::environment::QueryTarget;
use buck2_query::query::graph::node::LabeledNode;
use dupe::Dupe;

use crate::attrs::coerced::AttrView;
use crate::attrs::inspect_options::AttrInspectOptions;
use crate::nodes::unconfigured::TargetNode;
use crate::nodes::unconfigured::TargetNodeData;
use crate::nodes::unconfigured::TargetNodeRef;

impl<'a> TargetNodeRef<'a> {
    /// Gets a user-defined or special attribute with query defaults.
    pub fn query_attr(self, key: &str) -> Option<AttrView<'a>> {
        self.attr_or_none(key, AttrInspectOptions::All)
            .map(|attr| AttrView::Normal(attr.value))
            .or_else(|| self.special_attr_or_none(key).map(AttrView::Special))
    }
}

impl LabeledNode for TargetNode {
    type Key = TargetLabel;

    fn node_key(&self) -> &Self::Key {
        TargetNode::label(self)
    }
}

impl QueryTarget for TargetNode {
    type Attr<'a> = AttrView<'a>;

    fn rule_type(&self) -> Cow<'_, str> {
        Cow::Borrowed(TargetNodeData::rule_type(self).name())
    }

    fn name(&self) -> Cow<'_, str> {
        Cow::Borrowed(self.label().name().as_str())
    }

    fn buildfile_path(&self) -> buck2_error::Result<&BuildFilePath> {
        Ok(TargetNode::buildfile_path(self))
    }

    fn deps(&self) -> impl Iterator<Item = &Self::Key> + Send + '_ {
        TargetNode::deps(self)
    }

    fn exec_deps(&self) -> impl Iterator<Item = &Self::Key> + Send + '_ {
        TargetNode::exec_deps(self).iter()
    }

    fn target_deps(&self) -> impl Iterator<Item = &Self::Key> + Send + '_ {
        TargetNode::target_deps(self).iter()
    }

    fn configuration_deps(&self) -> impl Iterator<Item = &Self::Key> + Send + '_ {
        TargetNode::get_configuration_deps(self).map(|k| k.target())
    }

    fn toolchain_deps(&self) -> impl Iterator<Item = &Self::Key> + Send + '_ {
        TargetNode::toolchain_deps(self).iter()
    }
    fn tests(&self) -> buck2_error::Result<Option<impl Iterator<Item = Self::Key> + Send + '_>> {
        Ok(Some(self.tests().map(|t| t.target().dupe())))
    }

    fn attr_any_matches(
        attr: &Self::Attr<'_>,
        filter: &dyn Fn(&str) -> buck2_error::Result<bool>,
    ) -> buck2_error::Result<bool> {
        attr.any_matches(filter)
    }

    fn special_attrs_for_each<
        E: From<buck2_error::Error>,
        F: FnMut(&str, &Self::Attr<'_>) -> Result<(), E>,
    >(
        &self,
        filter: &dyn Fn(&str) -> bool,
        mut func: F,
    ) -> Result<(), E> {
        for (name, attr) in self.as_ref().filter_special_attrs(filter) {
            func(name, &AttrView::Special(attr))?;
        }
        Ok(())
    }

    fn attrs_for_each<
        E: From<buck2_error::Error>,
        F: FnMut(&str, &Self::Attr<'_>) -> Result<(), E>,
    >(
        &self,
        filter: &dyn Fn(&str) -> bool,
        mut func: F,
    ) -> Result<(), E> {
        for a in self.attrs(AttrInspectOptions::All) {
            if filter(a.name) {
                func(a.name, &AttrView::Normal(a.value))?;
            }
        }
        Ok(())
    }

    fn defined_attrs_for_each<
        E: From<buck2_error::Error>,
        F: FnMut(&str, &Self::Attr<'_>) -> Result<(), E>,
    >(
        &self,
        mut func: F,
    ) -> Result<(), E> {
        for a in self.attrs(AttrInspectOptions::DefinedOnly) {
            func(a.name, &AttrView::Normal(a.value))?;
        }
        Ok(())
    }

    fn map_attr<R, F: FnMut(Option<&Self::Attr<'_>>) -> R>(
        &self,
        key: &str,
        mut func: F,
    ) -> buck2_error::Result<R> {
        let attr = self
            .attr_or_none(key, AttrInspectOptions::All)
            .map(|a| AttrView::Normal(a.value));
        Ok(func(attr.as_ref()))
    }

    fn map_any_attr<R, F: FnMut(Option<&Self::Attr<'_>>) -> R>(
        &self,
        key: &str,
        mut func: F,
    ) -> buck2_error::Result<R> {
        Ok(func(self.as_ref().query_attr(key).as_ref()))
    }

    fn inputs_for_each<F: FnMut(CellPath) -> buck2_error::Result<()>>(
        &self,
        mut func: F,
    ) -> buck2_error::Result<()> {
        for input in self.inputs() {
            func(input)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use buck2_core::bzl::ImportPath;
    use buck2_core::plugins::PluginKindSet;
    use buck2_core::provider::label::ProvidersLabel;
    use buck2_core::target::label::label::TargetLabel;
    use buck2_query::query::syntax::simple::eval::set::TargetSet;

    use crate::attrs::arena::OwnedCoercedAttr;
    use crate::attrs::attr::Attribute;
    use crate::attrs::attr_type::AttrType;
    use crate::bzl_or_bxl_path::BzlOrBxlPath;
    use crate::nodes::unconfigured::TargetNode;
    use crate::nodes::unconfigured::testing::TargetNodeExt;
    use crate::provider_id_set::ProviderIdSet;
    use crate::rule_type::RuleType;
    use crate::rule_type::StarlarkRuleType;

    fn node(label: &str, rule_name: &str, dep: &str) -> TargetNode {
        TargetNode::testing_new(
            TargetLabel::testing_parse(label),
            RuleType::Starlark(Arc::new(StarlarkRuleType {
                path: BzlOrBxlPath::Bzl(ImportPath::testing_new("root//rules:defs.bzl")),
                name: rule_name.to_owned(),
            })),
            vec![(
                "deps",
                Attribute::new(
                    None,
                    "",
                    AttrType::list(AttrType::dep(ProviderIdSet::EMPTY, PluginKindSet::EMPTY)),
                )
                .unwrap(),
                OwnedCoercedAttr::new_with(|b| {
                    let dep = b.encode_dep(&ProvidersLabel::default_for(
                        TargetLabel::testing_parse(dep),
                    ))?;
                    b.encode_list(&[dep])
                })
                .unwrap(),
            )],
            None,
        )
    }

    fn labels(set: &TargetSet<TargetNode>) -> Vec<String> {
        set.iter().map(|t| t.label().to_string()).collect()
    }

    /// `nattrfilter` is the opposite of `attrfilter`, also for the `buck.*` special attributes.
    #[test]
    fn nattrfilter_supports_special_attributes() {
        let set = TargetSet::from_iter([node("root//bin:the_binary", "my_rule", "root//lib:lib1")]);
        let is_other_rule = |s: &str| Ok(s == "other_rule");
        assert!(
            set.attrfilter("buck.type", &is_other_rule)
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            labels(&set.nattrfilter("buck.type", &is_other_rule).unwrap()),
            vec!["root//bin:the_binary".to_owned()]
        );
        let is_my_rule = |s: &str| Ok(s == "my_rule");
        assert_eq!(
            labels(&set.attrfilter("buck.type", &is_my_rule).unwrap()),
            vec!["root//bin:the_binary".to_owned()]
        );
        assert!(
            set.nattrfilter("buck.type", &is_my_rule)
                .unwrap()
                .is_empty()
        );
        // User attributes work as documented.
        let is_lib1 = |s: &str| Ok(s == "root//lib:lib1");
        assert_eq!(
            labels(&set.attrfilter("deps", &is_lib1).unwrap()),
            vec!["root//bin:the_binary".to_owned()]
        );
        assert!(set.nattrfilter("deps", &is_lib1).unwrap().is_empty());
    }
}

/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

use std::any::Any;
use std::fmt;
use std::fmt::Write;
use std::hash::Hash;
use std::hash::Hasher;
use std::sync::Arc;
use std::sync::LazyLock;

use allocative::Allocative;
use buck2_analysis::analysis::env::RuleAnalysisAttrResolutionContext;
use buck2_analysis::analysis::env::get_deps_from_analysis_results;
use buck2_artifact::artifact::artifact_type::Artifact;
use buck2_build_api::anon_target::AnonTargetDependentAnalysisResults;
use buck2_build_api::anon_target::AnonTargetDyn;
use buck2_build_api::artifact_groups::promise::PromiseArtifactId;
use buck2_build_api::artifact_groups::promise::PromiseArtifactResolveError;
use buck2_build_api::interpreter::rule_defs::artifact::starlark_artifact_like::StarlarkArtifactView;
use buck2_core::configuration::data::ConfigurationData;
use buck2_core::configuration::pair::ConfigurationNoExec;
use buck2_core::content_hash::ContentBasedPathHash;
use buck2_core::deferred::base_deferred_key::BaseDeferredKey;
use buck2_core::deferred::base_deferred_key::BaseDeferredKeyDyn;
use buck2_core::deferred::base_deferred_key::PathResolutionError;
use buck2_core::execution_types::execution::ExecutionPlatformResolution;
use buck2_core::fs::buck_out_path::BuckOutPathKind;
use buck2_core::fs::project_rel_path::ProjectRelativePath;
use buck2_core::fs::project_rel_path::ProjectRelativePathBuf;
use buck2_core::global_cfg_options::GlobalCfgOptions;
use buck2_core::target::configured_target_label::ConfiguredTargetLabel;
use buck2_core::target::label::label::TargetLabel;
use buck2_data::ToProtoMessage;
use buck2_data::action_key_owner::BaseDeferredKeyProto;
use buck2_error::internal_error;
use buck2_fs::paths::forward_rel_path::ForwardRelativePath;
use buck2_hash::BuckDashMap;
use buck2_hash::BuckFixedSortedMap;
use buck2_hash::BuckHasher;
use buck2_hash::BuckMutInsertionMap;
use buck2_hash::BuckMutMap;
use buck2_interpreter::dice::starlark_provider::DynEvalKindKey;
use buck2_interpreter::dice::starlark_provider::StarlarkEvalKind;
use buck2_node::attrs::spec::AttributeSpec;
use buck2_node::attrs::values::SortedAttrValues;
use buck2_node::rule_type::StarlarkRuleType;
use buck2_util::strong_hasher::Blake3StrongHasher;
use buck2_util::strong_hasher::ContentIdentity;
use buck2_util::strong_hasher::StrongHash128;
use cmp_any::PartialEqAny;
use compact_str::CompactString;
use dupe::Dupe;
use pagable::Pagable;
use pagable::PagableDeserialize;
use pagable::PagableDeserializer;
use pagable::PagableInternArc;
use pagable::PagableSerialize;
use pagable::PagableSerializer;
use pagable::pagable_typetag;
use starlark::environment::Module;
use starlark::eval::Evaluator;
use starlark::values::UnpackValue;
use starlark::values::Value;
use starlark::values::ValueOf;
use starlark::values::structs::AllocStruct;
use starlark::values::structs::Struct;
use strong_hash::StrongHash;

use crate::anon_target_attr::AnonTargetAttr;
use crate::anon_target_attr_resolve::AnonTargetAttrResolution;
use crate::anon_target_attr_resolve::AnonTargetAttrResolutionContext;

/// The attribute values of an anon target.
///
/// Unlike `TargetNode`, every non-internal attribute is present: defaults
/// are filled in eagerly so that key equality does not distinguish a default
/// from the same value passed explicitly. Attribute names are not stored;
/// ids resolve against the [`AttributeSpec`] of the rule identified by the
/// `rule_type` stored alongside this in [`AnonTarget`].
pub(crate) type AnonAttrValues = SortedAttrValues<AnonTargetAttr>;

#[derive(Eq, PartialEq, Clone, Debug, Allocative)]
pub(crate) struct AnonTarget {
    /// Not necessarily a "real" target label that actually exists, but could be.
    name: TargetLabel,
    /// The type of the rule we are running.
    rule_type: Arc<StarlarkRuleType>,
    /// The attributes the target was defined with. Iteration order is
    /// deterministic (sorted by id), which the cached hashes below rely on.
    attrs: Arc<AnonAttrValues>,
    /// The execution configuration - same as the parent.
    exec_cfg: ConfigurationNoExec,
    /// Variant of the anon target, either bxl or bzl.
    variant: AnonTargetVariant,
    /// The cached content identity - we do have to cache this, it's quite perf sensitive.
    /// Output paths and `Display` use its first 64 bits.
    strong_hash: ContentIdentity<AnonTarget>,
    /// Cached hash value
    hash: u64,
}

/// The attributes are stored last, after the content identity, and in a row of their own:
/// a target read back from storage is looked up by its identity, and takes the attributes
/// of the interned target instead of reading them.
impl PagableSerialize for AnonTarget {
    fn pagable_serialize(&self, serializer: &mut dyn PagableSerializer) -> pagable::Result<()> {
        let Self {
            name,
            rule_type,
            attrs,
            exec_cfg,
            variant,
            strong_hash,
            hash,
        } = self;
        name.pagable_serialize(serializer)?;
        rule_type.pagable_serialize(serializer)?;
        exec_cfg.pagable_serialize(serializer)?;
        variant.pagable_serialize(serializer)?;
        strong_hash.pagable_serialize(serializer)?;
        hash.pagable_serialize(serializer)?;
        attrs.pagable_serialize(serializer)
    }
}

impl<'de> PagableDeserialize<'de> for AnonTarget {
    fn pagable_deserialize<D: PagableDeserializer<'de> + ?Sized>(
        deserializer: &mut D,
    ) -> pagable::Result<Self> {
        let name = TargetLabel::pagable_deserialize(deserializer)?;
        let rule_type = Arc::pagable_deserialize(deserializer)?;
        let exec_cfg = ConfigurationNoExec::pagable_deserialize(deserializer)?;
        let variant = AnonTargetVariant::pagable_deserialize(deserializer)?;
        let strong_hash = ContentIdentity::pagable_deserialize(deserializer)?;
        let hash = u64::pagable_deserialize(deserializer)?;
        // The attributes hold artifacts, which are read with the anon targets that own
        // them. A target is interned for as long as the daemon lives, so the one being
        // read is in memory with its attributes, and the copy read here is dropped for it.
        let interned = ANON_TARGET_INTERNER
            .get(&strong_hash)
            .map(|target| target.attrs.dupe());
        let attrs = match interned {
            Some(attrs) if deserializer.take_arc_key()?.is_some() => attrs,
            _ => Arc::pagable_deserialize(deserializer)?,
        };
        Ok(AnonTarget {
            name,
            rule_type,
            attrs,
            exec_cfg,
            variant,
            strong_hash,
            hash,
        })
    }
}

#[derive(Hash, Eq, PartialEq, Clone, Debug, Allocative, StrongHash, Pagable)]
pub(crate) enum AnonTargetVariant {
    Bzl,
    Bxl(GlobalCfgOptions),
}

static ANON_TARGET_INTERNER: LazyLock<BuckDashMap<ContentIdentity<AnonTarget>, Arc<AnonTarget>>> =
    LazyLock::new(BuckDashMap::default);

impl fmt::Display for AnonTarget {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} (anon: {:016x}) ({})",
            self.name(),
            self.strong_hash64(),
            self.exec_cfg()
        )
    }
}

impl Hash for AnonTarget {
    fn hash<H: Hasher>(&self, state: &mut H) {
        state.write_u64(self.hash);
    }
}

impl StrongHash for AnonTarget {
    fn strong_hash<H: Hasher>(&self, state: &mut H) {
        self.strong_hash.strong_hash128().strong_hash(state);
    }
}

impl PagableInternArc for AnonTarget {
    fn pagable_intern_arc(arc: Arc<Self>) -> Arc<Self> {
        ANON_TARGET_INTERNER
            .entry(arc.strong_hash)
            .or_insert(arc)
            .value()
            .dupe()
    }
}

pagable::register_typetag!(AnonTarget as dyn DynEvalKindKey);

impl AnonTarget {
    pub(crate) fn as_proto(&self) -> buck2_data::AnonTarget {
        buck2_data::AnonTarget {
            name: Some(self.name().as_proto()),
            execution_configuration: Some(self.exec_cfg().cfg().as_proto()),
            hash: format!("{:016x}", self.strong_hash64()),
        }
    }

    fn new(
        rule_type: Arc<StarlarkRuleType>,
        name: TargetLabel,
        attrs: AnonAttrValues,
        exec_cfg: ConfigurationNoExec,
        variant: AnonTargetVariant,
    ) -> Self {
        let mut full_hash = BuckHasher::default();
        rule_type.hash(&mut full_hash);
        name.hash(&mut full_hash);
        attrs.hash(&mut full_hash);
        exec_cfg.hash(&mut full_hash);
        variant.hash(&mut full_hash);
        let full_hash = full_hash.finish();

        // `StrongHash`, not `Hash`: the standard hash of a target label is 32 bits with many
        // collisions between similar names, and this hash names the output directory.
        let mut strong_hash = Blake3StrongHasher::new();
        rule_type.strong_hash(&mut strong_hash);
        name.strong_hash(&mut strong_hash);
        attrs.strong_hash(&mut strong_hash);
        exec_cfg.strong_hash(&mut strong_hash);
        variant.strong_hash(&mut strong_hash);
        let strong_hash = ContentIdentity::new(strong_hash.finalize128());

        AnonTarget {
            name,
            rule_type,
            attrs: Arc::new(attrs),
            exec_cfg,
            variant,
            hash: full_hash,
            strong_hash,
        }
    }

    /// The 64-bit strong hash, which names the output directory.
    pub(crate) fn strong_hash64(&self) -> u64 {
        self.strong_hash.prefix64()
    }

    /// The only way to obtain an `AnonTarget`: constructs it and returns the
    /// canonical allocation. Every requester of an equal target shares one
    /// `Arc`, as do the DICE key index and anything retaining requested keys.
    /// The intern key is the target's content identity. Entries live for the
    /// daemon lifetime, like the DICE key index entries that reference them.
    pub(crate) fn intern_new(
        rule_type: Arc<StarlarkRuleType>,
        name: TargetLabel,
        attrs: AnonAttrValues,
        exec_cfg: ConfigurationNoExec,
        variant: AnonTargetVariant,
    ) -> Arc<AnonTarget> {
        Self::new(rule_type, name, attrs, exec_cfg, variant).intern()
    }

    fn intern(self) -> Arc<AnonTarget> {
        ANON_TARGET_INTERNER
            .entry(self.strong_hash)
            .or_insert_with(|| Arc::new(self))
            .value()
            .dupe()
    }

    pub(crate) fn name(&self) -> &TargetLabel {
        &self.name
    }

    pub(crate) fn attrs(&self) -> &AnonAttrValues {
        &self.attrs
    }

    pub(crate) fn exec_cfg(&self) -> &ConfigurationNoExec {
        &self.exec_cfg
    }

    pub(crate) fn configured_label(&self) -> ConfiguredTargetLabel {
        // We need a configured label, but we don't have a real configuration (because it doesn't make sense),
        // so create a dummy version
        self.name().configure(ConfigurationData::unspecified())
    }

    pub(crate) fn anon_target_type(&self) -> &AnonTargetVariant {
        &self.variant
    }
}

impl AnonTargetDyn for AnonTarget {
    fn rule_type(&self) -> &Arc<StarlarkRuleType> {
        &self.rule_type
    }

    fn base_deferred_key(self: Arc<Self>) -> BaseDeferredKey {
        BaseDeferredKey::AnonTarget(self)
    }

    fn resolve_attrs<'v>(
        &self,
        env: &Module<'v>,
        attrs_spec: &AttributeSpec,
        dependents_analyses: AnonTargetDependentAnalysisResults<'_>,
        exec_resolution: ExecutionPlatformResolution,
    ) -> buck2_error::Result<ValueOf<'v, Struct<'v>>> {
        let dep_analysis_results =
            get_deps_from_analysis_results(dependents_analyses.dep_analysis_results)?;

        // No attributes are allowed to contain macros or other stuff, so an empty resolution context works
        let rule_analysis_attr_resolution_ctx = RuleAnalysisAttrResolutionContext {
            module: env,
            dep_analysis_results,
            query_results: BuckMutMap::default(),
            execution_platform_resolution: exec_resolution,
        };

        let resolution_ctx = AnonTargetAttrResolutionContext {
            promised_artifacts_map: dependents_analyses.promised_artifacts,
            rule_analysis_attr_resolution_ctx,
        };

        // Both `self.attrs` and `attr_specs()` are sorted by id, so a single
        // merge walk recovers each attribute's name.
        let mut resolved_attrs = Vec::with_capacity(self.attrs().len());
        let mut attr_specs = attrs_spec.attr_specs();
        for (id, attr) in self.attrs().iter() {
            let name = loop {
                let (name, spec_id, _) = attr_specs.next().ok_or_else(|| {
                    internal_error!("anon target attr id not in the rule's attribute spec")
                })?;
                if spec_id == *id {
                    break name;
                }
            };
            resolved_attrs.push((
                name,
                attr.resolve_single(self.name().pkg(), &resolution_ctx)?,
            ));
        }
        // The field order of `ctx.attrs` is user-visible (e.g. `dir()`, repr).
        // Storage order (attribute ids) is an internal detail; present the
        // fields in name order.
        resolved_attrs.sort_unstable_by_key(|(name, _)| *name);
        Ok(ValueOf::alloc(env.heap(), AllocStruct(resolved_attrs)))
    }

    fn get_fulfilled_promise_artifacts<'v>(
        self: Arc<Self>,
        promise_artifact_mappings: BuckMutInsertionMap<String, Value<'v>>,
        anon_target_result: Value<'v>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> buck2_error::Result<BuckFixedSortedMap<PromiseArtifactId, Artifact>> {
        promise_artifact_mappings
            .values()
            .enumerate()
            .map(|(id, func)| {
                let artifact = eval.eval_function(*func, &[anon_target_result], &[])?;

                let promise_id =
                    PromiseArtifactId::new(BaseDeferredKey::AnonTarget(self.dupe()), id);

                match StarlarkArtifactView::unpack_value(artifact)? {
                    Some(artifact) => Ok((
                        promise_id,
                        artifact.as_input_artifact_like().get_bound_artifact()?,
                    )),
                    None => {
                        Err(PromiseArtifactResolveError::NotAnArtifact(artifact.to_repr()).into())
                    }
                }
            })
            .collect()
    }

    fn eval_kind(self: Arc<Self>) -> StarlarkEvalKind {
        StarlarkEvalKind::AnonTarget(self)
    }
}

#[pagable_typetag]
impl BaseDeferredKeyDyn for AnonTarget {
    fn eq_token(&self) -> PartialEqAny<'_> {
        PartialEqAny::new(self)
    }

    fn hash(&self) -> u64 {
        self.hash
    }

    fn strong_hash(&self) -> StrongHash128 {
        self.strong_hash.strong_hash128()
    }

    fn make_hashed_path(
        &self,
        base: &ProjectRelativePath,
        prefix: &ForwardRelativePath,
        action_key: Option<&str>,
        path: &ForwardRelativePath,
        path_resolution_method: BuckOutPathKind,
        content_hash: Option<&ContentBasedPathHash>,
    ) -> buck2_error::Result<ProjectRelativePathBuf> {
        let cell_relative_path = self.name().pkg().cell_relative_path().as_str();
        let mut configuration_path_hash = CompactString::with_capacity(16);
        let path_hash = if path_resolution_method == BuckOutPathKind::Configuration {
            // Unpadded on purpose, unlike the key's `Display` and every other
            // key hash: this hex is baked into existing output paths, and
            // padding it would change ~1/16 of anon paths and invalidate
            // their action cache entries.
            write!(&mut configuration_path_hash, "{:x}", self.strong_hash64())
                .expect("u64 hex formatting fits in 16 bytes");
            configuration_path_hash.as_str()
        } else if let Some(content_hash) = content_hash {
            content_hash.as_str()
        } else {
            return Err(PathResolutionError::ContentBasedPathWithNoContentHash(
                path.to_buf(),
            ))?;
        };

        // It is performance critical that we use slices and allocate via `join` instead of
        // repeated calls to `join` on the path object because `join` allocates on each call,
        // which has a significant impact.
        let parts = [
            base.as_str(),
            "/",
            prefix.as_str(),
            "-anon/",
            self.name().pkg().cell_name().as_str(),
            if path_resolution_method == BuckOutPathKind::Configuration {
                "/"
            } else {
                ""
            },
            if path_resolution_method == BuckOutPathKind::Configuration {
                self.exec_cfg().cfg().output_hash().as_str()
            } else {
                ""
            },
            cell_relative_path,
            if cell_relative_path.is_empty() {
                ""
            } else {
                "/"
            },
            path_hash,
            "/__",
            self.name().name().as_str(),
            "__",
            action_key.unwrap_or_default(),
            if action_key.is_none() { "" } else { "__" },
            "/",
            path.as_str(),
        ];

        Ok(ProjectRelativePathBuf::unchecked_new(parts.concat()))
    }

    fn configured_label(&self) -> Option<ConfiguredTargetLabel> {
        Some(self.configured_label())
    }

    fn rule_type_name(&self) -> Option<&str> {
        Some(self.rule_type.name.as_str())
    }

    fn to_proto(&self) -> BaseDeferredKeyProto {
        BaseDeferredKeyProto::AnonTarget(self.as_proto())
    }

    fn into_any(self: Arc<Self>) -> Arc<dyn Any + Send + Sync> {
        self
    }

    fn global_cfg_options(&self) -> Option<GlobalCfgOptions> {
        match &self.variant {
            AnonTargetVariant::Bzl => None,
            AnonTargetVariant::Bxl(global_cfg_options) => Some(global_cfg_options.dupe()),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use buck2_core::bzl::ImportPath;
    use buck2_core::configuration::pair::ConfigurationNoExec;
    use buck2_core::deferred::base_deferred_key::BaseDeferredKeyDyn;
    use buck2_core::fs::buck_out_path::BuckOutPathKind;
    use buck2_core::fs::project_rel_path::ProjectRelativePath;
    use buck2_core::provider::label::ProvidersLabel;
    use buck2_core::target::label::label::TargetLabel;
    use buck2_fs::paths::forward_rel_path::ForwardRelativePath;
    use buck2_node::attrs::spec::AttributeId;
    use buck2_node::attrs::values::SortedAttrValues;
    use buck2_node::bzl_or_bxl_path::BzlOrBxlPath;
    use buck2_node::rule_type::StarlarkRuleType;
    use buck2_util::vec2::Vec2;

    use super::AnonTarget;
    use super::AnonTargetVariant;
    use crate::anon_target_attr::AnonTargetAttr;

    /// `ctx.actions.anon_target(shadow, {"target": <label>})` with the default name.
    fn shadow(label: &str) -> AnonTarget {
        // `AttributeId` has no public constructor; it derives `Deserialize` over its index.
        let id: AttributeId = serde_json::from_str("0").unwrap();
        let mut attrs = Vec2::new();
        attrs.push(
            id,
            AnonTargetAttr::Label(ProvidersLabel::default_for(TargetLabel::testing_parse(
                label,
            ))),
        );
        AnonTarget::new(
            Arc::new(StarlarkRuleType {
                path: BzlOrBxlPath::Bzl(ImportPath::testing_new("root//:defs.bzl")),
                name: "shadow".to_owned(),
            }),
            TargetLabel::testing_parse("anon//:shadow"),
            SortedAttrValues::new(attrs),
            ConfigurationNoExec::testing_new(),
            AnonTargetVariant::Bzl,
        )
    }

    fn out_path(t: &AnonTarget) -> String {
        t.make_hashed_path(
            ProjectRelativePath::unchecked_new("buck-out/v2"),
            ForwardRelativePath::unchecked_new("gen"),
            None,
            ForwardRelativePath::unchecked_new("out.txt"),
            BuckOutPathKind::Configuration,
            None,
        )
        .unwrap()
        .as_str()
        .to_owned()
    }

    /// 33 anon targets that differ only in a label attribute whose target names are 8 bytes
    /// long and share their first 4 bytes.
    fn similar_targets() -> Vec<AnonTarget> {
        (0..33)
            .map(|i| shadow(&format!("root//pkg:lib_{i:04}")))
            .collect()
    }

    /// Distinct anon targets get distinct `strong_hash` values and output paths, also when they
    /// differ only in a label whose 32-bit `Hash` collides with another's.
    #[test]
    fn test_distinct_anon_targets_get_distinct_output_paths() {
        let targets = similar_targets();
        for i in 0..targets.len() {
            for j in i + 1..targets.len() {
                assert_ne!(targets[i], targets[j]);
                assert_ne!(
                    targets[i].strong_hash, targets[j].strong_hash,
                    "{i} and {j} share a strong hash"
                );
                assert_ne!(out_path(&targets[i]), out_path(&targets[j]));
            }
        }
    }

    /// A target that paging reads back is the interned allocation.
    #[test]
    fn paged_in_target_is_the_interned_one() -> pagable::Result<()> {
        use buck2_core::deferred::base_deferred_key::BaseDeferredKey;
        use dupe::Dupe;
        use pagable::PagableDeserialize;
        use pagable::PagableSerialize;
        use pagable::testing::TestingDeserializer;
        use pagable::testing::TestingSerializer;

        let target = shadow("root//pkg:paged").intern();
        let mut serializer = TestingSerializer::new();
        target.pagable_serialize(&mut serializer)?;
        let bytes = serializer.finish();
        let read = Arc::<AnonTarget>::pagable_deserialize(&mut TestingDeserializer::new(&bytes))?;
        assert!(Arc::ptr_eq(&read, &target));

        let key = BaseDeferredKey::AnonTarget(target.dupe());
        let mut serializer = TestingSerializer::new();
        key.pagable_serialize(&mut serializer)?;
        let bytes = serializer.finish();
        let read = BaseDeferredKey::pagable_deserialize(&mut TestingDeserializer::new(&bytes))?;
        let BaseDeferredKey::AnonTarget(read) = read else {
            panic!("expected an anon target key, got {read}");
        };
        assert!(
            std::ptr::addr_eq(Arc::as_ptr(&read), Arc::as_ptr(&target)),
            "a key read back through `BaseDeferredKey` should be the interned target"
        );
        Ok(())
    }

    /// A target read back from storage takes the attributes of the interned target, and
    /// reads its own when no such target is interned.
    #[test]
    fn paged_in_target_reads_its_attributes_only_when_it_is_not_interned() -> pagable::Result<()> {
        use pagable::PagableDeserialize;
        use pagable::PagableSerialize;
        use pagable::storage::handle::PagableStorageHandle;
        use pagable::storage::in_memory::InMemoryPagableStorage;
        use pagable::storage::support::SerializerForPaging;
        use pagable::storage::traits::ArcSerCache;

        fn read_back(target: &AnonTarget) -> pagable::Result<AnonTarget> {
            let memory = InMemoryPagableStorage::new();
            let storage = memory.handle();
            let mut serializer = SerializerForPaging::new(storage.storage_context());
            target.pagable_serialize(&mut serializer)?;
            let (bytes, arcs) = serializer.finish();
            let key = storage
                .page_out_item(bytes, arcs, &ArcSerCache::new(), storage.storage_context())
                .map_err(|error| pagable::anyhow!("page out: {error:?}"))?;
            // So that an arc read from storage is a new allocation.
            storage.arc_cache().clear();
            let data = storage.fetch_data_blocking(&key)?;
            let handle = PagableStorageHandle::new(memory.handle());
            AnonTarget::pagable_deserialize(&mut handle.root_deserializer(key, &data))
        }

        let interned = shadow("root//pkg:stored_and_interned").intern();
        let read = read_back(&interned)?;
        assert_eq!(read, *interned);
        assert!(Arc::ptr_eq(&read.attrs, &interned.attrs));

        let not_interned = shadow("root//pkg:stored_and_not_interned");
        let read = read_back(&not_interned)?;
        assert_eq!(read, not_interned);
        assert!(!Arc::ptr_eq(&read.attrs, &not_interned.attrs));
        Ok(())
    }

    /// A hash that includes an anon target covers the target's whole identity.
    #[test]
    fn test_strong_hash_feeds_the_whole_identity() {
        use std::hash::Hasher;

        use buck2_util::strong_hasher::Blake3StrongHasher;
        use strong_hash::StrongHash;

        fn hashed(feed: impl FnOnce(&mut Blake3StrongHasher)) -> u64 {
            let mut hasher = Blake3StrongHasher::new();
            feed(&mut hasher);
            hasher.finish()
        }

        let target = shadow("root//pkg:lib");
        let identity = BaseDeferredKeyDyn::strong_hash(&target);
        let through_target = hashed(|h| StrongHash::strong_hash(&target, h));
        assert_eq!(through_target, hashed(|h| identity.strong_hash(h)));
        assert_ne!(through_target, hashed(|h| h.write_u64(identity.prefix64())));
    }

    #[test]
    fn interning_dedups_identical_targets() {
        let a = shadow("root//pkg:interned_a").intern();
        let b = shadow("root//pkg:interned_a").intern();
        assert!(
            Arc::ptr_eq(&a, &b),
            "identical targets must intern to one allocation"
        );
        let c = shadow("root//pkg:interned_c").intern();
        assert!(
            !Arc::ptr_eq(&a, &c),
            "distinct targets must not share an allocation"
        );
    }
}

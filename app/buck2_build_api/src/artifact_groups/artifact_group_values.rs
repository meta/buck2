/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

use std::hash::Hash;
use std::hash::Hasher;
use std::sync::Arc;

use allocative::Allocative;
use buck2_artifact::artifact::artifact_dyn::ArtifactDyn;
use buck2_artifact::artifact::artifact_type::Artifact;
use buck2_core::fs::artifact_path_resolver::ArtifactFs;
use buck2_error::BuckErrorContext;
use buck2_error::internal_error;
use buck2_execute::artifact::group::artifact_group_values_dyn::ArtifactGroupValuesDyn;
use buck2_execute::artifact_value::ArtifactValue;
use buck2_execute::digest_config::DigestConfig;
use buck2_execute::directory::ActionSharedDirectory;
use buck2_execute::directory::INTERNER;
use buck2_execute::directory::LazyActionDirectoryBuilder;
use buck2_execute::directory::insert_artifact_lazy;
use buck2_hash::BuckMutSet;
use buck2_util::strong_hasher::Blake3StrongHasher;
use buck2_util::strong_hasher::OnceStrongHash128;
use buck2_util::strong_hasher::StrongHash128;
use dupe::Dupe;
use mini_vec::MiniBoxSlice;
use pagable::DeferredValue;
use pagable::Pagable;
use pagable::PagableDeserialize;
use pagable::PagableDeserializer;
use pagable::PagableSerialize;
use pagable::PagableSerializer;
use pagable::StorageState;
use ref_cast::RefCast;
use smallvec::SmallVec;
use smallvec::smallvec;
use starlark::pagable::DeferredFieldReadsEnabled;
use strong_hash::StrongHash;

/// Present in the context of a paging store whose page-outs store a fingerprint with the
/// values of a transitive set projection (`hydration.projection_fingerprints`).
pub struct ProjectionFingerprintsEnabled;

impl StorageState for ProjectionFingerprintsEnabled {}

/// The [`ArtifactValue`]s for an [`crate::artifact_groups::ArtifactGroup`].
#[derive(Clone, Dupe, Allocative, RefCast)]
#[repr(transparent)]
pub struct ArtifactGroupValues(pub(super) Arc<ArtifactGroupValuesData>);

impl PagableSerialize for ArtifactGroupValues {
    fn pagable_serialize(&self, serializer: &mut dyn PagableSerializer) -> pagable::Result<()> {
        // A stored set has its fingerprint, so that one read back is compared by it.
        if serializer
            .storage_context()
            .get::<ProjectionFingerprintsEnabled>()
            .is_some()
        {
            self.fingerprint();
        }
        self.0.pagable_serialize(serializer)
    }
}

impl<'de> PagableDeserialize<'de> for ArtifactGroupValues {
    fn pagable_deserialize<D: PagableDeserializer<'de> + ?Sized>(
        deserializer: &mut D,
    ) -> pagable::Result<Self> {
        Ok(Self(Arc::pagable_deserialize(deserializer)?))
    }
}

impl ArtifactGroupValues {
    /// Create a new instance of ArtifactGroupValues for a TransitiveSetProjection. This expects
    /// that all the children *will* have a Directory.
    pub fn new(
        values: SmallVec<[(Artifact, ArtifactValue); 1]>,
        children: Vec<Self>,
        artifact_fs: &ArtifactFs,
        digest_config: DigestConfig,
    ) -> buck2_error::Result<Self> {
        let mut builder = LazyActionDirectoryBuilder::empty();

        for (artifact, value) in values.iter() {
            if artifact.path_resolution_requires_artifact_value() {
                let path = artifact
                    .resolve_path(artifact_fs, Some(&value.content_based_path_hash()))
                    .buck_error_context("Invalid artifact")?;
                insert_artifact_lazy(&mut builder, path, value)?;
            } else {
                let path = artifact
                    .resolve_path(artifact_fs, None)
                    .buck_error_context("Invalid artifact")?;
                insert_artifact_lazy(&mut builder, path, value)?;
            }
        }

        for child in children.iter() {
            // NOTE: Technically, we could fall back to iterating the artifacts in the
            // ArtifactGroupValues here, but we *do* rely on the fact that TransitiveSetProjections
            // produce intermediate directories, so if they don't, it is preferable to report it.
            let child_dir =
                child.0.directory.as_ref().ok_or_else(|| {
                    internal_error!("TransitiveSetProjection was missing directory!")
                })?;

            builder
                .merge(child_dir.dupe())
                .buck_error_context("Merge failed")?;
        }

        let directory = builder
            .finalize()?
            .fingerprint(digest_config.as_directory_serializer())
            .shared(&*INTERNER);

        Ok(Self(Arc::new(ArtifactGroupValuesData {
            values,
            children: children.into(),
            directory: Some(directory),
            fingerprint: OnceStrongHash128::new(),
        })))
    }

    pub fn from_artifact(artifact: Artifact, value: ArtifactValue) -> Self {
        Self(Arc::new(ArtifactGroupValuesData {
            values: smallvec![(artifact, value)],
            children: MiniBoxSlice::new(),
            directory: None,
            fingerprint: OnceStrongHash128::new(),
        }))
    }

    pub fn add_to_directory(
        &self,
        builder: &mut LazyActionDirectoryBuilder,
        artifact_fs: &ArtifactFs,
    ) -> buck2_error::Result<()> {
        if let Some(d) = self.0.directory.as_ref() {
            builder.merge(d.dupe())?;
            return Ok(());
        }

        for (artifact, value) in self.iter() {
            let projrel_path = artifact.resolve_path(
                artifact_fs,
                if artifact.path_resolution_requires_artifact_value() {
                    Some(value.content_based_path_hash())
                } else {
                    None
                }
                .as_ref(),
            )?;
            insert_artifact_lazy(builder, projrel_path, value)?;
        }

        Ok(())
    }

    pub fn iter(&self) -> impl Iterator<Item = &(Artifact, ArtifactValue)> {
        TransitiveSetIterator::new(self)
    }

    pub fn iter_many<'a>(
        values: impl IntoIterator<Item = &'a Self>,
    ) -> impl Iterator<Item = &'a (Artifact, ArtifactValue)> {
        TransitiveSetIterator::new_many(values)
    }

    /// Equal for two sets exactly when they hold the same artifacts with the same values,
    /// grouped into the same children in the same order.
    ///
    /// The first call computes it, and that of every set under this one that has none.
    pub fn fingerprint(&self) -> StrongHash128 {
        self.0.fingerprint()
    }

    /// Whether both sets hold equal artifacts and values of their own, and the very same
    /// children.
    ///
    /// A child is the value of another projection, of which DICE keeps one, so while nothing
    /// is paged out an equal child is the very same child.
    pub fn shallow_equals(&self, other: &Self) -> bool {
        let this = &self.0;
        let other = &other.0;

        this.values == other.values
            && this
                .children
                .iter()
                .eq_by(&other.children, |x, y| Arc::ptr_eq(&x.0, &y.0))
    }

    /// Whether `shallow_equals` could say no for equal sets: it does where a child is not
    /// the very same, and a child that was paged out is read back as another one. Such a
    /// child has a fingerprint.
    fn may_equal_a_paged_out_child(&self, other: &Self) -> bool {
        let has_fingerprint = |set: &Self| set.0.fingerprint.get().is_some();
        self.0.values == other.0.values
            && self.0.children.len() == other.0.children.len()
            && self
                .0
                .children
                .iter()
                .zip(other.0.children.iter())
                .any(|(child, other_child)| {
                    !Arc::ptr_eq(&child.0, &other_child.0)
                        && (has_fingerprint(child) || has_fingerprint(other_child))
                })
    }

    /// Called before `cached.same_set(recomputed)`, with both sets in memory, on the thread
    /// that recomputed the value.
    ///
    /// Computes the fingerprints `same_set` needs, which it must not compute itself. A
    /// daemon that has paged nothing out needs none.
    pub(super) fn prepare_same_set(cached: &Self, recomputed: &Self) {
        if cached.0.fingerprint.get().is_some() {
            // A page-out or an earlier comparison gave the cached set its fingerprint.
            recomputed.fingerprint();
        } else if cached.may_equal_a_paged_out_child(recomputed) {
            cached.fingerprint();
            recomputed.fingerprint();
        }
    }

    /// Whether both are the same set: by fingerprint where both have one, and otherwise as
    /// `shallow_equals`.
    pub(super) fn same_set(&self, other: &Self) -> bool {
        match (self.0.fingerprint.get(), other.0.fingerprint.get()) {
            (Some(fingerprint), Some(other_fingerprint)) => fingerprint == other_fingerprint,
            _ => self.shallow_equals(other),
        }
    }
}

#[derive(Allocative, Pagable)]
pub struct ArtifactGroupValuesData {
    pub(super) values: SmallVec<[(Artifact, ArtifactValue); 1]>,
    pub(super) children: MiniBoxSlice<ArtifactGroupValues>,
    /// If set, a precomputed directory represented the union of all values in this
    /// ArtifactGroupValuesData.
    pub(super) directory: Option<ActionSharedDirectory>,
    /// See [`ArtifactGroupValues::fingerprint`]. Empty until something asks for it, so that
    /// a build which never does is not made to compute it.
    fingerprint: OnceStrongHash128,
}

// With the `Arc` header a set fills the 96 byte allocation size.
buck2_util::size_assert::words_of_type!(ArtifactGroupValuesData, 10);

impl ArtifactGroupValuesData {
    fn fingerprint(&self) -> StrongHash128 {
        // Sets nest as deep as the dependency graph, so the sets to visit are kept here and
        // not on the call stack.
        let mut pending = vec![self];
        loop {
            let set = *pending
                .last()
                .expect("holds `self` until its fingerprint is returned");
            if let Some(fingerprint) = set.fingerprint.get() {
                pending.pop();
                if pending.is_empty() {
                    return fingerprint;
                }
                continue;
            }
            let visited = pending.len();
            pending.extend(
                set.children
                    .iter()
                    .map(|child| &*child.0)
                    .filter(|child| child.fingerprint.get().is_none()),
            );
            if pending.len() == visited {
                set.fingerprint.set(set.hash_with_children());
            }
        }
    }

    /// A hash of the set's own artifacts and values, then of its children's fingerprints,
    /// which they must have.
    fn hash_with_children(&self) -> StrongHash128 {
        let mut hasher = Blake3StrongHasher::new();
        // The counts keep a set's own values from being read as a child's, and the reverse.
        hasher.write_usize(self.values.len());
        for (artifact, value) in self.values.iter() {
            artifact.strong_hash(&mut hasher);
            value.strong_hash(&mut hasher);
        }
        hasher.write_usize(self.children.len());
        for child in self.children.iter() {
            child
                .0
                .fingerprint
                .get()
                .expect("a set's children are fingerprinted before it")
                .hash(&mut hasher);
        }
        hasher.finalize128()
    }
}

/// The DICE value of a transitive set projection.
///
/// Stored with the set's fingerprint ahead of the set, so a value read back from the paging
/// store is compared by fingerprint without restoring the set below it. Consumers use
/// `values`, which restores it and can fail when the stored data is unreadable.
///
/// With `hydration.projection_fingerprints` off it is stored without a fingerprint, and
/// read back with its set.
#[derive(Allocative)]
pub struct DiceArtifactGroupValues(DeferredValue<Arc<ArtifactGroupValuesData>, StrongHash128>);

impl DiceArtifactGroupValues {
    pub fn new(values: ArtifactGroupValues) -> Self {
        Self(DeferredValue::new(values.0))
    }

    /// The set, unless it is still to be read back from the paging store.
    fn set_in_memory(&self) -> Option<&ArtifactGroupValues> {
        if self.0.is_resolved() {
            self.0.read().ok().map(ArtifactGroupValues::ref_cast)
        } else {
            None
        }
    }

    /// The set's fingerprint, if it has one. A value whose set is still to be read back does.
    fn known_fingerprint(&self) -> Option<StrongHash128> {
        match self.set_in_memory() {
            Some(set) => set.0.fingerprint.get(),
            None => Some(
                *self
                    .0
                    .metadata_or_else(|_| unreachable!("a set built in memory is in memory")),
            ),
        }
    }

    /// Called before `cached.same_set(recomputed)`, on the thread that recomputed the value.
    pub(super) fn prepare_same_set(cached: &Self, recomputed: &Self) {
        let Some(recomputed) = recomputed.set_in_memory() else {
            return;
        };
        match cached.set_in_memory() {
            Some(cached) => ArtifactGroupValues::prepare_same_set(cached, recomputed),
            // What was read back of the cached value is its fingerprint.
            None => {
                recomputed.fingerprint();
            }
        }
    }

    /// Whether both hold the same set.
    ///
    /// DICE keeps one of two equal values and drops the other. If the one it keeps was read
    /// back from the paging store and its set is still unread, it would have to read back a
    /// set equal to one already in memory, so here it takes that one over instead.
    pub(super) fn same_set(&self, other: &Self) -> bool {
        let same = match (self.set_in_memory(), other.set_in_memory()) {
            (Some(set), Some(other_set)) => set.same_set(other_set),
            _ => self
                .known_fingerprint()
                .is_some_and(|fingerprint| Some(fingerprint) == other.known_fingerprint()),
        };
        if same {
            for (unread, read) in [(self, other), (other, self)] {
                if !unread.0.is_resolved()
                    && let Some(set) = read.set_in_memory()
                {
                    unread.0.adopt(set.0.dupe());
                }
            }
        }
        same
    }

    pub fn values(&self) -> buck2_error::Result<ArtifactGroupValues> {
        Ok(ArtifactGroupValues(
            self.0
                .read()
                .buck_error_context("Failed to restore transitive set projection values")?
                .dupe(),
        ))
    }
}

impl PagableSerialize for DiceArtifactGroupValues {
    fn pagable_serialize(&self, serializer: &mut dyn PagableSerializer) -> pagable::Result<()> {
        let set = self.0.read()?;
        let fingerprint = serializer
            .storage_context()
            .get::<ProjectionFingerprintsEnabled>()
            .map(|_| ArtifactGroupValues::ref_cast(set).fingerprint());
        fingerprint.pagable_serialize(serializer)?;
        set.pagable_serialize(serializer)
    }
}

impl<'de> PagableDeserialize<'de> for DiceArtifactGroupValues {
    fn pagable_deserialize<D: PagableDeserializer<'de> + ?Sized>(
        deserializer: &mut D,
    ) -> pagable::Result<Self> {
        let Some(fingerprint) = Option::<StrongHash128>::pagable_deserialize(deserializer)? else {
            // The set is all there is to compare the value by, so it is read back now.
            return Ok(Self(DeferredValue::new(Arc::pagable_deserialize(
                deserializer,
            )?)));
        };
        let enabled = deserializer
            .storage_context()
            .get::<DeferredFieldReadsEnabled>()
            .is_some();
        Ok(Self(DeferredValue::deserialize_arc_with_metadata(
            deserializer,
            enabled,
            fingerprint,
        )?))
    }
}

/// An opaque identifier for the identity of a ArtifactGroupValue. There is no operation on this
/// that makes sense except for comparison.
#[derive(Hash, Eq, PartialEq)]
pub struct ArtifactValueIdentity(usize);

impl TransitiveSetContainer for ArtifactGroupValues {
    type Value = (Artifact, ArtifactValue);
    type Identity = ArtifactValueIdentity;

    fn values(&self) -> &[Self::Value] {
        &self.0.values
    }

    fn children(&self) -> &[Self] {
        &self.0.children
    }

    fn identity(&self) -> Self::Identity {
        ArtifactValueIdentity(Arc::as_ptr(&self.0) as usize)
    }
}

trait TransitiveSetContainer: Sized {
    type Value: Sized;
    type Identity: Hash + Eq + PartialEq;

    fn values(&self) -> &[Self::Value];

    fn children(&self) -> &[Self];

    fn identity(&self) -> Self::Identity;
}

struct TransitiveSetIterator<'a, C, V, I> {
    values: &'a [V],
    queue: Vec<&'a C>,
    seen: BuckMutSet<I>,
}

impl<'a, C>
    TransitiveSetIterator<
        'a,
        C,
        <C as TransitiveSetContainer>::Value,
        <C as TransitiveSetContainer>::Identity,
    >
where
    C: TransitiveSetContainer,
{
    fn new(container: &'a C) -> Self {
        let mut ret = Self {
            values: container.values(),
            queue: Vec::new(),
            seen: BuckMutSet::default(),
        };
        ret.enqueue_children(container.children());
        ret
    }

    fn new_many(containers: impl IntoIterator<Item = &'a C>) -> Self {
        let mut ret = Self {
            values: &[],
            queue: Vec::new(),
            seen: BuckMutSet::default(),
        };
        ret.enqueue_roots(containers);
        ret
    }

    fn enqueue_roots(&mut self, roots: impl IntoIterator<Item = &'a C>) {
        let roots = roots.into_iter().collect::<Vec<_>>();
        for t in roots.into_iter().rev() {
            if self.seen.insert(t.identity()) {
                self.queue.push(t);
            }
        }
    }

    fn enqueue_children(&mut self, transitive: &'a [C]) {
        for t in transitive.iter().rev() {
            if self.seen.insert(t.identity()) {
                self.queue.push(t);
            }
        }
    }
}

impl<'a, C> Iterator
    for TransitiveSetIterator<
        'a,
        C,
        <C as TransitiveSetContainer>::Value,
        <C as TransitiveSetContainer>::Identity,
    >
where
    C: TransitiveSetContainer,
{
    type Item = &'a <C as TransitiveSetContainer>::Value;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            if let Some((v, rest)) = self.values.split_first() {
                self.values = rest;
                return Some(v);
            }

            let next = self.queue.pop()?;
            self.values = next.values();
            self.enqueue_children(next.children());
        }
    }
}

impl ArtifactGroupValuesDyn for ArtifactGroupValues {
    fn iter(&self) -> Box<dyn Iterator<Item = (&dyn ArtifactDyn, &ArtifactValue)> + '_> {
        Box::new(
            self.iter()
                .map(|(artifact, value)| (artifact as &dyn ArtifactDyn, value)),
        )
    }

    fn add_to_directory(
        &self,
        builder: &mut LazyActionDirectoryBuilder,
        artifact_fs: &ArtifactFs,
    ) -> buck2_error::Result<()> {
        self.add_to_directory(builder, artifact_fs)
    }
}

#[cfg(test)]
mod tests {
    use buck2_artifact::actions::key::ActionIndex;
    use buck2_artifact::actions::key::ActionKey;
    use buck2_artifact::artifact::artifact_type::testing::BuildArtifactTestingExt;
    use buck2_artifact::artifact::build_artifact::BuildArtifact;
    use buck2_artifact::artifact::output_type::OutputType;
    use buck2_artifact::artifact::source_artifact::SourceArtifact;
    use buck2_common::external_symlink::ExternalSymlink;
    use buck2_common::file_ops::metadata::FileMetadata;
    use buck2_common::file_ops::metadata::TrackedFileDigest;
    use buck2_core::cells::CellResolver;
    use buck2_core::cells::cell_root_path::CellRootPathBuf;
    use buck2_core::cells::name::CellName;
    use buck2_core::configuration::data::ConfigurationData;
    use buck2_core::content_hash::ContentBasedPathHash;
    use buck2_core::deferred::base_deferred_key::BaseDeferredKey;
    use buck2_core::deferred::key::DeferredHolderKey;
    use buck2_core::fs::buck_out_path::BuckOutPathKind;
    use buck2_core::fs::buck_out_path::BuckOutPathResolver;
    use buck2_core::fs::buck_out_path::BuildArtifactPath;
    use buck2_core::fs::project::ProjectRoot;
    use buck2_core::fs::project_rel_path::ProjectRelativePath;
    use buck2_core::fs::project_rel_path::ProjectRelativePathBuf;
    use buck2_core::package::source_path::SourcePath;
    use buck2_core::target::configured_target_label::ConfiguredTargetLabel;
    use buck2_execute::directory::ActionDirectoryBuilder;
    use buck2_execute::directory::insert_artifact;
    use buck2_fs::paths::abs_norm_path::AbsNormPathBuf;
    use buck2_fs::paths::forward_rel_path::ForwardRelativePath;
    use buck2_fs::paths::forward_rel_path::ForwardRelativePathBuf;
    use buck2_util::arc_str::ThinArcS;

    use super::*;

    fn artifact(name: &str) -> (Artifact, ArtifactValue) {
        let target =
            ConfiguredTargetLabel::testing_parse("cell//pkg:foo", ConfigurationData::testing_new());

        let artifact = BuildArtifact::testing_new(target.dupe(), name, ActionIndex::new(0));

        let value = ArtifactValue::file(DigestConfig::testing_default().empty_file());

        (Artifact::from(artifact), value)
    }

    impl ArtifactGroupValuesData {
        fn value(mut self, v: &(Artifact, ArtifactValue)) -> Self {
            self.values.push((v.0.dupe(), v.1.dupe()));
            self
        }

        fn chain(mut self, child: &ArtifactGroupValues) -> Self {
            let mut children = std::mem::take(&mut self.children).into_vec();
            children.push(child.dupe());
            self.children = children.into();
            self
        }

        fn build(self) -> ArtifactGroupValues {
            ArtifactGroupValues(Arc::new(self))
        }
    }

    fn builder() -> ArtifactGroupValuesData {
        ArtifactGroupValuesData {
            values: Default::default(),
            children: Default::default(),
            directory: None,
            fingerprint: OnceStrongHash128::new(),
        }
    }

    fn other_action_artifact(name: &str) -> (Artifact, ArtifactValue) {
        let target =
            ConfiguredTargetLabel::testing_parse("cell//pkg:foo", ConfigurationData::testing_new());
        let artifact = BuildArtifact::testing_new(target, name, ActionIndex::new(1));
        let value = ArtifactValue::file(DigestConfig::testing_default().empty_file());
        (Artifact::from(artifact), value)
    }

    /// The values of a transitive set projection.
    fn set(
        values: &[(Artifact, ArtifactValue)],
        children: &[&ArtifactGroupValues],
    ) -> ArtifactGroupValues {
        let fs = ArtifactFs::new(
            CellResolver::testing_with_name_and_path(
                CellName::testing_new("cell"),
                CellRootPathBuf::new(ProjectRelativePathBuf::unchecked_new("cell_path".into())),
            ),
            BuckOutPathResolver::new(ProjectRelativePathBuf::unchecked_new("buck_out".into())),
            ProjectRoot::new(AbsNormPathBuf::try_from(std::env::current_dir().unwrap()).unwrap())
                .unwrap(),
        );
        ArtifactGroupValues::new(
            values.iter().cloned().collect(),
            children.iter().map(|child| (*child).dupe()).collect(),
            &fs,
            DigestConfig::testing_default(),
        )
        .unwrap()
    }

    #[test]
    fn test_fingerprint_is_equal_for_equal_sets_only() {
        let a0 = artifact("a0");
        let a1 = artifact("a1");
        let a2 = artifact("a2");
        let child1 = set(std::slice::from_ref(&a1), &[]);
        let child2 = set(std::slice::from_ref(&a2), &[]);
        let fingerprint = set(std::slice::from_ref(&a0), &[&child1, &child2]).fingerprint();

        let rebuilt1 = set(&[artifact("a1")], &[]);
        let rebuilt2 = set(&[artifact("a2")], &[]);
        assert_eq!(
            fingerprint,
            set(&[artifact("a0")], &[&rebuilt1, &rebuilt2]).fingerprint(),
            "a set rebuilt from equal artifacts and children has the same fingerprint"
        );
        assert_ne!(
            child1.fingerprint(),
            child2.fingerprint(),
            "a different artifact path"
        );
        assert_ne!(
            child1.fingerprint(),
            set(&[other_action_artifact("a1")], &[]).fingerprint(),
            "the same path produced by a different action"
        );
        assert_ne!(
            fingerprint,
            set(std::slice::from_ref(&a0), &[&child2, &child1]).fingerprint(),
            "the same children in a different order"
        );
        assert_ne!(
            fingerprint,
            set(std::slice::from_ref(&a0), &[&child1]).fingerprint(),
            "a child fewer"
        );
        assert_ne!(
            set(&[a1.clone(), a2.clone()], &[]).fingerprint(),
            set(std::slice::from_ref(&a1), &[&child2]).fingerprint(),
            "an artifact held directly rather than through a child"
        );
    }

    /// Pairs of an artifact and its value, each unlike the first in one way.
    fn pairs_differing_in_one_way() -> Vec<(&'static str, (Artifact, ArtifactValue))> {
        let digest_config = DigestConfig::testing_default();
        let target = |label: &str, configuration: ConfigurationData| {
            ConfiguredTargetLabel::testing_parse(label, configuration)
        };
        let foo = || target("cell//pkg:foo", ConfigurationData::testing_new());
        let key = |target: ConfiguredTargetLabel, action: u32| {
            ActionKey::new(
                DeferredHolderKey::Base(BaseDeferredKey::TargetLabel(target)),
                ActionIndex::new(action),
            )
        };
        let path = |target: ConfiguredTargetLabel, kind: BuckOutPathKind| {
            BuildArtifactPath::new(
                BaseDeferredKey::TargetLabel(target),
                ForwardRelativePath::new("out").unwrap().to_buf(),
                kind,
            )
        };
        let built = |target: ConfiguredTargetLabel, action: u32| {
            BuildArtifact::new(
                path(target.dupe(), BuckOutPathKind::Configuration),
                key(target, action),
                OutputType::File,
            )
            .unwrap()
        };
        let artifact = || Artifact::from(built(foo(), 0));
        let no_projection = || ThinArcS::from(ForwardRelativePath::empty());
        let file = |content: &str, is_executable: bool| {
            ArtifactValue::file(FileMetadata {
                digest: TrackedFileDigest::from_content(
                    content.as_bytes(),
                    digest_config.cas_digest_config(),
                ),
                is_executable,
            })
        };
        let value = || file("content", false);
        let directory = |entries: &[(&str, ArtifactValue)]| {
            let mut builder = ActionDirectoryBuilder::empty_non_exhaustive();
            for (name, value) in entries {
                insert_artifact(
                    &mut builder,
                    ProjectRelativePath::unchecked_new(name).to_owned(),
                    value,
                )
                .unwrap();
            }
            builder
                .fingerprint(digest_config.as_directory_serializer())
                .shared(&*INTERNER)
        };

        vec![
            ("the first", (artifact(), value())),
            ("file content", (artifact(), file("other content", false))),
            ("executable bit", (artifact(), file("content", true))),
            (
                "a directory",
                (
                    artifact(),
                    ArtifactValue::dir(directory(&[("content", value())])),
                ),
            ),
            (
                "a symlink",
                (
                    artifact(),
                    ArtifactValue::external_symlink(Arc::new(
                        ExternalSymlink::new("/content".into(), ForwardRelativePathBuf::default())
                            .unwrap(),
                    )),
                ),
            ),
            (
                "what the value depends on",
                (
                    artifact(),
                    ArtifactValue::new(
                        value().entry().dupe(),
                        Some(directory(&[("dep", value())])),
                    ),
                ),
            ),
            (
                "content-based path hash",
                (
                    artifact(),
                    value().with_content_based_path_hash(ContentBasedPathHash::Scratch),
                ),
            ),
            (
                "output type",
                (
                    Artifact::from(
                        BuildArtifact::new(
                            path(foo(), BuckOutPathKind::Configuration),
                            key(foo(), 0),
                            OutputType::Directory,
                        )
                        .unwrap(),
                    ),
                    value(),
                ),
            ),
            (
                "how the path is resolved",
                (
                    Artifact::from(
                        BuildArtifact::new(
                            path(foo(), BuckOutPathKind::ContentHash),
                            key(foo(), 0),
                            OutputType::File,
                        )
                        .unwrap(),
                    ),
                    value(),
                ),
            ),
            (
                "a path inside the artifact",
                (
                    Artifact::new(
                        built(foo(), 0),
                        ThinArcS::from(ForwardRelativePath::new("inside").unwrap()),
                        0,
                    ),
                    value(),
                ),
            ),
            (
                "hidden path components",
                (Artifact::new(built(foo(), 0), no_projection(), 1), value()),
            ),
            ("the action", (Artifact::from(built(foo(), 1)), value())),
            (
                "the target",
                (
                    Artifact::from(built(
                        target("cell//pkg:bar", ConfigurationData::testing_new()),
                        0,
                    )),
                    value(),
                ),
            ),
            (
                "the target's configuration",
                (
                    Artifact::from(built(
                        target("cell//pkg:foo", ConfigurationData::unspecified()),
                        0,
                    )),
                    value(),
                ),
            ),
            (
                "a source file",
                (
                    Artifact::new(
                        SourceArtifact::new(SourcePath::testing_new("cell//pkg", "out")),
                        no_projection(),
                        0,
                    ),
                    value(),
                ),
            ),
        ]
    }

    #[test]
    fn test_fingerprint_differs_wherever_an_artifact_or_its_value_does() {
        let fingerprint =
            |pair: &(Artifact, ArtifactValue)| builder().value(pair).build().fingerprint();
        let pairs = pairs_differing_in_one_way();
        let rebuilt = pairs_differing_in_one_way();
        for (i, (what, pair)) in pairs.iter().enumerate() {
            assert_eq!(pair, &rebuilt[i].1, "{what}: built again");
            assert_eq!(
                fingerprint(pair),
                fingerprint(&rebuilt[i].1),
                "{what}: built again"
            );
            for (other_what, other) in &pairs[..i] {
                assert_ne!(pair, other, "{what} and {other_what}");
                assert_ne!(
                    fingerprint(pair),
                    fingerprint(other),
                    "{what} and {other_what}"
                );
            }
        }

        let (first, second) = (&pairs[0].1, &pairs[1].1);
        assert_ne!(
            builder().value(first).value(second).build().fingerprint(),
            builder().value(second).value(first).build().fingerprint(),
            "the same pairs in another order"
        );
    }

    #[test]
    fn test_fingerprint_computed_by_several_threads_at_once() {
        let a = artifact("a");
        let children = |count: usize| -> Vec<_> {
            (0..count)
                .map(|_| set(std::slice::from_ref(&a), &[]))
                .collect()
        };
        let shared = children(100);
        let shared: Vec<_> = shared.iter().collect();
        let roots: Vec<_> = (0..8).map(|_| set(&[], &shared)).collect();

        let fingerprints: Vec<_> = std::thread::scope(|scope| {
            let threads: Vec<_> = roots
                .iter()
                .map(|root| scope.spawn(move || root.fingerprint()))
                .collect();
            threads
                .into_iter()
                .map(|thread| thread.join().unwrap())
                .collect()
        });

        // An equal set, fingerprinted by this thread alone.
        let alone = children(100);
        let expected = set(&[], &alone.iter().collect::<Vec<_>>()).fingerprint();
        assert!(fingerprints.iter().all(|f| *f == expected));
    }

    #[test]
    fn test_fingerprint_is_computed_when_asked_for() {
        let child = set(&[artifact("a1")], &[]);
        let parent = set(&[artifact("a0")], &[&child]);
        let grandparent = set(&[], &[&parent]);
        assert_eq!(parent.0.fingerprint.get(), None);

        let fingerprint = grandparent.fingerprint();
        assert_eq!(grandparent.0.fingerprint.get(), Some(fingerprint));
        assert!(
            parent.0.fingerprint.get().is_some() && child.0.fingerprint.get().is_some(),
            "a set's fingerprint needs those of the sets under it"
        );
    }

    #[test]
    fn test_fingerprint_of_deeply_nested_sets() {
        let mut nested = set(&[artifact("a")], &[]);
        for _ in 0..100_000 {
            nested = set(&[], &[&nested]);
        }

        // A call per set would need far more stack than this.
        let fingerprinted = std::thread::Builder::new()
            .stack_size(64 << 10)
            .spawn(move || {
                nested.fingerprint();
                nested
            })
            .unwrap()
            .join()
            .unwrap();
        // Dropping the sets is a call per set.
        std::mem::forget(fingerprinted);
    }

    #[test]
    fn test_same_set_without_a_page_out() {
        let child = set(&[artifact("a2")], &[]);
        let cached = set(&[artifact("a1")], &[&child]);

        let recomputed = set(&[artifact("a1")], &[&child]);
        ArtifactGroupValues::prepare_same_set(&cached, &recomputed);
        assert!(cached.same_set(&recomputed));
        let changed = set(&[artifact("a1")], &[&set(&[artifact("a3")], &[])]);
        ArtifactGroupValues::prepare_same_set(&cached, &changed);
        assert!(!cached.same_set(&changed));
        assert!(
            [&cached, &recomputed, &changed, &child]
                .iter()
                .all(|set| set.0.fingerprint.get().is_none()),
            "no fingerprint should be computed for sets that were never paged out"
        );
    }

    #[test]
    fn test_same_set_after_a_page_out() {
        // A page-out gives the sets it writes their fingerprints, and a set read back is
        // another allocation.
        let stored = |set: ArtifactGroupValues| {
            set.fingerprint();
            set
        };
        let cached = stored(set(&[artifact("a1")], &[&set(&[artifact("a2")], &[])]));
        let recomputed = set(&[artifact("a1")], &[&set(&[artifact("a2")], &[])]);
        ArtifactGroupValues::prepare_same_set(&cached, &recomputed);
        assert!(cached.same_set(&recomputed));

        let changed = set(&[artifact("a1")], &[&set(&[artifact("a3")], &[])]);
        ArtifactGroupValues::prepare_same_set(&cached, &changed);
        assert!(!cached.same_set(&changed));
    }

    #[test]
    fn test_same_set_with_only_a_child_paged_out() {
        // This page-out was cancelled after it wrote the child and before the set above it.
        let child = set(&[artifact("a2")], &[]);
        child.fingerprint();
        let cached = set(&[artifact("a1")], &[&child]);
        let read_back = set(&[artifact("a2")], &[]);
        let recomputed = set(&[artifact("a1")], &[&read_back]);

        assert!(!cached.same_set(&recomputed), "not prepared");
        ArtifactGroupValues::prepare_same_set(&cached, &recomputed);
        assert!(cached.same_set(&recomputed));

        let changed = set(&[artifact("a1")], &[&set(&[artifact("a3")], &[])]);
        ArtifactGroupValues::prepare_same_set(&cached, &changed);
        assert!(!cached.same_set(&changed));
    }

    #[test]
    fn test_iter() {
        let a1 = artifact("a1");
        let a2 = artifact("a1");
        let a3 = artifact("a1");

        let v2 = builder().value(&a2).build();
        let v3 = builder().value(&a3).build();
        let values = builder().value(&a1).chain(&v2).chain(&v3).build();

        let mut iter = values.iter();
        assert_eq!(iter.next(), Some(&a1));
        assert_eq!(iter.next(), Some(&a2));
        assert_eq!(iter.next(), Some(&a3));
        assert_eq!(iter.next(), None);
    }

    #[test]
    fn test_shallow_eq() {
        let a1 = artifact("a1");
        let a2 = artifact("a1");
        let a3 = artifact("a1");

        let v2 = builder().value(&a2).build();
        let v3 = builder().value(&a3).build();

        {
            let s1 = builder().value(&a1).chain(&v2).chain(&v3).build();
            let s2 = builder().value(&a1).chain(&v2).chain(&v3).build();
            assert!(s1.shallow_equals(&s2));
        }

        {
            // Different artifacts
            let s1 = builder().value(&a1).chain(&v2).chain(&v3).build();
            let s2 = builder().chain(&v2).chain(&v3).build();
            assert!(!s1.shallow_equals(&s2));
        }

        {
            // Different children
            let s1 = builder().value(&a1).chain(&v2).chain(&v3).build();
            let s2 = builder().value(&a1).chain(&v2).build();
            assert!(!s1.shallow_equals(&s2));
        }
    }

    #[test]
    fn test_iter_many_dedups_shared_children() {
        let a1 = artifact("a1");
        let a2 = artifact("a2");
        let a3 = artifact("a3");

        let shared = builder().value(&a2).build();
        let r1 = builder().value(&a1).chain(&shared).build();
        let r2 = builder().value(&a3).chain(&shared).build();

        let all = ArtifactGroupValues::iter_many([&r1, &r2]).collect::<Vec<_>>();
        assert_eq!(all, vec![&a1, &a2, &a3]);
    }
}

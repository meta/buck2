/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

use std::fmt::Debug;

use allocative::Allocative;
use dupe::Dupe;
use embed::FromIter;
use embed::ThinBox;
use embed::embed;
use itertools::Either;
use itertools::Itertools;
use mini_vec::MiniVec;
use variant_name::VariantName;

use crate::core::graph::revision::Revision;
use crate::deps::encoding::SPEncoder;
use crate::deps::iterator::SeriesNodeIterator;
use crate::deps::iterator::SeriesParallelDepsIteratorItem;
use crate::key::DiceKey;

/// One dep edge: the dep's key plus the revision of the value the compute observed for it.
///
/// In a certificate `R` is [`Revision`]. While a compute records its deps it is
/// `Option<Revision>`: a transient dep has no interned identity to record, and makes the
/// compute's own value transient, so its deps never become a certificate.
#[derive(Copy, Clone, Dupe, Debug, Allocative)]
pub(crate) struct DepEdge<R = Revision> {
    pub(crate) key: DiceKey,
    pub(crate) revision: R,
}

impl<R> DepEdge<R> {
    pub(crate) fn new(key: DiceKey, revision: R) -> Self {
        Self { key, revision }
    }
}

/// The revision type of a dep list's edges. It also decides how the list holds more than one
/// edge: `Option<Revision>` edges are still being recorded and sit in growable storage, and
/// `Revision` edges are certified and sit in one exactly sized allocation.
pub(crate) trait DepRevision: Copy + Debug + Allocative + 'static {
    /// The storage of a non-trivial dep list.
    type Many: Debug + Allocative;

    fn deps(many: &Self::Many) -> &[DepEdge<Self>];

    /// The encoded series-parallel structure of the deps.
    fn spec(many: &Self::Many) -> &[u32];

    fn trailing_deps_start(many: &Self::Many) -> u32;

    fn many_from_edges(edges: Vec<DepEdge<Self>>) -> Self::Many;
}

impl DepRevision for Option<Revision> {
    type Many = Box<SPDepsManyRecorder>;

    fn deps(many: &Self::Many) -> &[DepEdge<Self>] {
        &many.deps
    }

    fn spec(many: &Self::Many) -> &[u32] {
        &many.spec
    }

    fn trailing_deps_start(many: &Self::Many) -> u32 {
        many.trailing_deps_start
    }

    fn many_from_edges(edges: Vec<DepEdge<Self>>) -> Self::Many {
        Box::new(SPDepsManyRecorder::serial_from_edges(edges))
    }
}

impl DepRevision for Revision {
    type Many = ThinBox<SPDepsManyData>;

    fn deps(many: &Self::Many) -> &[DepEdge<Self>] {
        many.deps()
    }

    fn spec(many: &Self::Many) -> &[u32] {
        many.spec()
    }

    fn trailing_deps_start(many: &Self::Many) -> u32 {
        many.trailing_deps_start
    }

    fn many_from_edges(edges: Vec<DepEdge<Self>>) -> Self::Many {
        SPDepsManyDataBuilder {
            trailing_deps_start: 0,
            deps: edges,
            spec: Vec::<u32>::new(),
        }
        .into_thin_box()
    }
}

/// The DiceComputations compute apis are designed so that in normal usage the graph of
/// inter-dep data dependencies within a compute node form a series-parallel graph.
///
/// The [SeriesParallelDeps] records the deps and the structure of that graph so that
/// when we recompute we can check keys in parallel but avoid requesting a key that
/// would not be requested by calling the compute directly in that state. Each dep is
/// recorded as a [`DepEdge`], i.e. together with the revision the compute observed, so
/// that a dep check can decide "same value as before?" by revision equality. `R` is the
/// edges' revision type, see [`DepEdge`] and [`DepRevision`].
///
/// For non-trivial graphs, we will encode the graph as a flat list of edges and an
/// encoding of the description of the graph.
///
/// The `SeriesNodeIterator` and `ParallelNodeIterator` provide a fairly readable
/// implementation of decoding and traversing the graph.
///
/// A Series node is a sequence of keys and parallel nodes. It's encoding is a sequence of two items:
///   SPItem::Keys(v): Indicates that the next v keys are part of this series
///   SPItem::Parallel{keys: x, specs: y}: Indicates that the next `x` keys and `y` specs form a parallel node
///
/// If a Series node has remaining keys not covered by its spec, the remaining keys are all part of the series.
///
/// A Parallel node is a set of Series nodes. A parallel node of series nodes S1, S2, and S3 will have:
///
/// ```ignore
/// keys = keys(S1) + keys(S2) + keys(S3)
/// spec = header(S1) + spec(S1) + header(S2) + spec(S2) + header(S3) + spec(S3)
/// ```
///
/// Where `spec(S1)` is the encoding of a series Node as described above and `header(S1)` is a SPSeriesHeader, which
/// is one of two items:
///   SPSeriesHeader::Simple(n): Indicates the series has no nested parallel nodes and is just a series of n keys (and 0 specs).
///   SPSeriesHeader::Complex{keys: x, specs: y}: Indicates a complex series that covers the next x keys and y specs.
///
/// For both SPItem::Parallel and SPSeriesHeader::Complex, the specs value is the size of the encoded specs.
#[derive(Allocative, Debug)]
pub(crate) enum SeriesParallelDeps<R: DepRevision = Revision> {
    None,
    /// It's very common for a parallel compute to record only a single dep and so we have an optimized case for that.
    One(DepEdge<R>),
    /// Once a set of deps becomes non-trivial, it's held the way its revision type says.
    Many(R::Many),
}

mini_vec::size_assert::words_of_type!(SeriesParallelDeps, 2);

impl SeriesParallelDeps<Option<Revision>> {
    pub(crate) fn insert(&mut self, edge: DepEdge<Option<Revision>>) {
        match self {
            SeriesParallelDeps::None => *self = SeriesParallelDeps::One(edge),
            SeriesParallelDeps::One(..) => self.upgrade_to_many().push(edge),
            SeriesParallelDeps::Many(v) => v.push(edge),
        }
    }

    fn upgrade_to_many(&mut self) -> &mut SPDepsManyRecorder {
        match self {
            SeriesParallelDeps::None => {
                *self = SeriesParallelDeps::Many(Box::new(SPDepsManyRecorder::new()));
                self.unwrap_many_mut()
            }
            SeriesParallelDeps::One(..) => {
                let v = std::mem::replace(
                    self,
                    SeriesParallelDeps::Many(Box::new(SPDepsManyRecorder::new())),
                );
                let edge = match v {
                    SeriesParallelDeps::One(edge) => edge,
                    _ => unreachable!(),
                };
                let many = self.unwrap_many_mut();
                many.push(edge);
                many
            }
            SeriesParallelDeps::Many(v) => &mut *v,
        }
    }

    fn unwrap_many_mut(&mut self) -> &mut SPDepsManyRecorder {
        match self {
            SeriesParallelDeps::Many(v) => &mut *v,
            _ => panic!(),
        }
    }

    pub(crate) fn insert_parallel(
        &mut self,
        parallel: impl Iterator<Item = Self>,
        new_keys: u32,
        new_specs: u32,
    ) {
        self.upgrade_to_many()
            .insert_parallel(parallel, new_keys, new_specs);
    }
}

impl<R: DepRevision> SeriesParallelDeps<R> {
    pub(crate) fn header(&self) -> SPSeriesHeader {
        match self {
            SeriesParallelDeps::None => SPSeriesHeader::Simple { key_count: 0 },
            SeriesParallelDeps::One(..) => SPSeriesHeader::Simple { key_count: 1 },
            SeriesParallelDeps::Many(many) => {
                let (deps, spec) = (R::deps(many), R::spec(many));
                if spec.is_empty() {
                    SPSeriesHeader::Simple {
                        key_count: deps.len().try_into().unwrap(),
                    }
                } else {
                    SPSeriesHeader::Complex {
                        key_count: deps.len().try_into().unwrap(),
                        spec_count: spec.len().try_into().unwrap(),
                    }
                }
            }
        }
    }

    pub(crate) fn serial_from_edges(mut edges: Vec<DepEdge<R>>) -> Self {
        match edges.len() {
            0 => SeriesParallelDeps::None,
            1 => SeriesParallelDeps::One(
                edges
                    .pop()
                    .expect("should hold the one edge its length reports"),
            ),
            _ => SeriesParallelDeps::Many(R::many_from_edges(edges)),
        }
    }

    pub(crate) fn iter_keys(&self) -> impl Iterator<Item = DiceKey> + '_ {
        self.iter_edges().map(|e| e.key)
    }

    /// Flat iteration over the dep edges, discarding the series-parallel structure.
    pub(crate) fn iter_edges(&self) -> impl Iterator<Item = DepEdge<R>> + '_ {
        match self {
            SeriesParallelDeps::None => Either::Left(None.into_iter()),
            SeriesParallelDeps::One(edge) => Either::Left(Some(*edge).into_iter()),
            SeriesParallelDeps::Many(m) => Either::Right(R::deps(m).iter().copied()),
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        match self {
            SeriesParallelDeps::None => true,
            SeriesParallelDeps::One(..) => false,
            SeriesParallelDeps::Many(many) => R::deps(many).is_empty(),
        }
    }

    /// Same series-parallel shape and same keys in the same order, ignoring the per-edge
    /// revisions: whether a recompute read the same deps, whatever their values were.
    pub(crate) fn equal_ignoring_revisions<R2: DepRevision>(
        &self,
        other: &SeriesParallelDeps<R2>,
    ) -> bool {
        match (self, other) {
            (SeriesParallelDeps::None, SeriesParallelDeps::None) => true,
            (SeriesParallelDeps::One(a), SeriesParallelDeps::One(b)) => a.key == b.key,
            (SeriesParallelDeps::Many(a), SeriesParallelDeps::Many(b)) => {
                let (a_deps, b_deps) = (R::deps(a), R2::deps(b));
                R::spec(a) == R2::spec(b)
                    && R::trailing_deps_start(a) == R2::trailing_deps_start(b)
                    && a_deps.len() == b_deps.len()
                    && a_deps.iter().zip(b_deps).all(|(a, b)| a.key == b.key)
            }
            _ => false,
        }
    }

    pub(crate) fn iter(&self) -> impl Iterator<Item = SeriesParallelDepsIteratorItem<'_, R>> {
        match self {
            SeriesParallelDeps::None => {
                Either::Left(Option::<SeriesParallelDepsIteratorItem<R>>::None.into_iter())
            }
            SeriesParallelDeps::One(edge) => {
                Either::Left(Some(SeriesParallelDepsIteratorItem::Key(*edge)).into_iter())
            }
            SeriesParallelDeps::Many(v) => Either::Right(SeriesNodeIterator::new(
                R::deps(v).iter(),
                R::spec(v).iter(),
            )),
        }
    }
}

impl SeriesParallelDeps<Option<Revision>> {
    /// The deps a valid value was computed from, as the premises of its certificate. A valid
    /// value has no transient dep (`DiceValidity::and`), so every edge has a revision.
    pub(crate) fn certify(self) -> SeriesParallelDeps {
        fn certify_edge(edge: DepEdge<Option<Revision>>) -> DepEdge {
            DepEdge::new(
                edge.key,
                edge.revision
                    .expect("a valid value never depends on a transient one"),
            )
        }
        match self {
            SeriesParallelDeps::None => SeriesParallelDeps::None,
            SeriesParallelDeps::One(edge) => SeriesParallelDeps::One(certify_edge(edge)),
            SeriesParallelDeps::Many(many) => {
                let SPDepsManyRecorder {
                    deps,
                    spec,
                    trailing_deps_start,
                } = *many;
                SeriesParallelDeps::Many(
                    SPDepsManyDataBuilder {
                        trailing_deps_start,
                        deps: FromIter::new(deps.iter().copied().map(certify_edge)),
                        spec,
                    }
                    .into_thin_box(),
                )
            }
        }
    }
}

impl SeriesParallelDeps {
    /// Whether the list holds its edges in an allocation of its own.
    pub(crate) fn is_allocated(&self) -> bool {
        matches!(self, SeriesParallelDeps::Many(..))
    }

    /// An equal list. One that [`Self::is_allocated`] gets a new allocation.
    pub(crate) fn reallocated(&self) -> Self {
        match self {
            SeriesParallelDeps::None => SeriesParallelDeps::None,
            SeriesParallelDeps::One(edge) => SeriesParallelDeps::One(*edge),
            SeriesParallelDeps::Many(many) => SeriesParallelDeps::Many(
                SPDepsManyDataBuilder {
                    trailing_deps_start: many.trailing_deps_start,
                    deps: many.deps(),
                    spec: many.spec(),
                }
                .into_thin_box(),
            ),
        }
    }
}

/// Two dep lists are equal when they are traces of the same computational circumstances:
/// [`SeriesParallelDeps::equal_ignoring_revisions`] and every edge records the same revision on
/// both sides. Two empty lists are equal: a value with no tracked deps is a function of its
/// untracked input alone, which the certificate's ε accounts for.
impl PartialEq for SeriesParallelDeps {
    fn eq(&self, other: &Self) -> bool {
        self.equal_ignoring_revisions(other)
            && self
                .iter_edges()
                .zip(other.iter_edges())
                .all(|(a, b)| a.revision == b.revision)
    }
}

impl dice_core::Premises for SeriesParallelDeps {
    fn premises(&self) -> impl Iterator<Item = dice_core::Premise> + '_ {
        self.iter_edges().map(|edge| dice_core::Premise {
            key: edge.key,
            revision: edge.revision,
        })
    }
}

fn fmt_many<R>(
    f: &mut std::fmt::Formatter<'_>,
    deps: &[DepEdge<R>],
    spec: &[u32],
    trailing_deps_start: u32,
) -> std::fmt::Result {
    f.debug_struct("SeriesParallelDeps")
        .field(
            "deps",
            &format!("[{}]", deps.iter().map(|e| e.key.index).join(",")),
        )
        .field("spec", &format!("[{:?}]", spec))
        .field("trailing_deps_start", &trailing_deps_start)
        .finish()
}

/// A certified non-trivial dep list: the edges and the encoded series-parallel structure in
/// one exactly sized allocation.
#[embed(derive(Allocative))]
pub(crate) struct SPDepsManyData {
    trailing_deps_start: u32,
    deps: [DepEdge],
    /// Encoded series-parallel graph structure — tells how to read the deps
    /// list as a series-parallel graph.
    spec: [u32],
}

impl Debug for SPDepsManyData {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        fmt_many(f, self.deps(), self.spec(), self.trailing_deps_start)
    }
}

/// A non-trivial dep list that a compute is still recording, in growable storage.
#[derive(Allocative)]
pub(crate) struct SPDepsManyRecorder {
    deps: MiniVec<DepEdge<Option<Revision>>>,
    /// Encoded series-parallel graph structure — tells how to read the deps
    /// list as a series-parallel graph.
    spec: MiniVec<u32>,
    trailing_deps_start: u32,
}

impl Debug for SPDepsManyRecorder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        fmt_many(f, &self.deps, &self.spec, self.trailing_deps_start)
    }
}

impl SPDepsManyRecorder {
    fn new() -> Self {
        Self {
            deps: MiniVec::new(),
            spec: MiniVec::new(),
            trailing_deps_start: 0,
        }
    }

    fn push(&mut self, edge: DepEdge<Option<Revision>>) {
        self.deps.push(edge);
    }

    fn serial_from_edges(edges: Vec<DepEdge<Option<Revision>>>) -> Self {
        Self {
            deps: edges.into(),
            spec: MiniVec::new(),
            trailing_deps_start: 0,
        }
    }

    fn insert_parallel(
        &mut self,
        parallel: impl Iterator<Item = SeriesParallelDeps<Option<Revision>>>,
        new_keys: u32,
        new_specs: u32,
    ) {
        let trailing_keys = (self.deps.len() - (self.trailing_deps_start as usize))
            .try_into()
            .unwrap();
        let trailing_keys = match trailing_keys {
            0 => None,
            n => Some(SPItem::Keys { key_count: n }),
        };
        let parallel_item = SPItem::Parallel {
            key_count: new_keys.try_into().unwrap(),
            spec_count: new_specs.try_into().unwrap(),
        };

        let mut total_new_specs = new_specs;
        if let Some(v) = &trailing_keys {
            total_new_specs += v.encoded_len();
        }
        total_new_specs += parallel_item.encoded_len();
        let total_new_specs = total_new_specs as usize;

        self.deps.reserve(new_keys as usize);
        let expected_total_specs = self.spec.len() + total_new_specs;
        self.spec.reserve(total_new_specs);

        if let Some(v) = trailing_keys {
            self.spec.write_item(v)
        }
        self.spec.write_item(parallel_item);

        for dep in parallel {
            self.spec.write_series_header(dep.header());
            match dep {
                SeriesParallelDeps::None => {}
                SeriesParallelDeps::One(edge) => {
                    self.deps.push(edge);
                }
                SeriesParallelDeps::Many(other) => {
                    self.spec.extend(other.spec);
                    self.deps.extend(other.deps);
                }
            }
        }

        assert_eq!(self.spec.len(), expected_total_specs);
        self.trailing_deps_start = self.deps.len().try_into().unwrap();
    }
}

/// SPSeriesHeader describes the total encoded size of a series node.
#[derive(Debug, Copy, Clone, Dupe, VariantName, Eq, PartialEq)]
pub(crate) enum SPSeriesHeader {
    /// A series node with no parallel children.
    Simple { key_count: u32 },
    /// A series node with parallel children. key_count and spec_count here indicate the full size of this encoded series node and all of its (transitive) children.
    Complex { key_count: u32, spec_count: u32 },
}

impl SPSeriesHeader {
    pub(crate) fn keys_len(&self) -> u32 {
        match self {
            SPSeriesHeader::Simple { key_count } => *key_count,
            SPSeriesHeader::Complex { key_count, .. } => *key_count,
        }
    }
}

/// SPItem represents part of a series node. A series node consists of a sequence of keys and parallel nodes, and a "part" is
/// either a set of sequential keys or a single parallel node.
#[derive(Debug, Copy, Clone, Dupe, VariantName, Eq, PartialEq)]
pub(crate) enum SPItem {
    Keys {
        key_count: u32,
    },
    /// The key_count and spec_count here are the full size of the encoded parallel node and all of its (transitive) children.
    Parallel {
        key_count: u32,
        spec_count: u32,
    },
}

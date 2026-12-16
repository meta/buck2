/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

//! Sorts pre-dexed libraries into primary and secondary dex merge groups for an Android APK.
//!
//! Native Rust drop-in replacement for `prelude//android/tools:sort_pre_dexed_files`
//! (`sort_pre_dexed_files.py`). Parses `filter_dex` JSON batch files in parallel with `rayon`
//! using zero-copy borrowed string slices and produces a semantically identical `dex_plan.json`.

use std::borrow::Cow;
use std::fmt;
use std::fs::File;
use std::io::BufWriter;
use std::io::Write;
use std::path::Path;
use std::path::PathBuf;

use anyhow::Context;
use anyhow::bail;
use clap::Parser;
use indexmap::IndexMap;
use indexmap::IndexSet;
use rayon::prelude::*;
use rustc_hash::FxHashMap;
use serde::Deserialize;
use serde::Deserializer;
use serde::Serialize;
use serde::de;
use serde::de::MapAccess;
use serde::de::SeqAccess;
use serde::de::Visitor;

const ROOT_MODULE: &str = "dex";
const DEX_REF_LIMIT: i64 = 65536;
const CANARY_TYPE_REF_COUNT: i64 = 2;
const DEFAULT_STABLE_SECONDARY_BUCKETS: usize = 64;
const MIN_LIBS_FOR_STABLE_BUCKETS: usize = 256;
const MIN_SHARDS_PER_STABLE_BUCKET: usize = 6;

/// Deterministic 64-bit FNV-1a hash for stable target -> bucket assignment.
fn stable_bucket_index(owner_target: &str, num_buckets: usize) -> usize {
    const FNV_OFFSET_BASIS: u64 = 0xcbf29ce484222325;
    const FNV_PRIME: u64 = 0x100000001b3;
    let mut hash = FNV_OFFSET_BASIS;
    for byte in owner_target.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(FNV_PRIME);
    }
    (hash as usize) % num_buckets
}

#[derive(Parser, Debug)]
#[command(name = "sort_pre_dexed_files")]
#[command(about = "Sort pre-dexed files into dex merge groups.")]
struct Args {
    /// Paths to filter_dex JSON output files
    #[arg(long = "filter-dex-outputs", num_args = 1.., required = true)]
    filter_dex_outputs: Vec<PathBuf>,

    /// JSON file mapping identifier -> owner target label
    #[arg(long = "lib-metadata", required = true)]
    lib_metadata: PathBuf,

    /// APK module graph file (for Voltron builds)
    #[arg(long = "module-graph")]
    module_graph: Option<PathBuf>,

    /// Secondary dex weight limit in bytes
    #[arg(long = "weight-limit", required = true)]
    weight_limit: i64,

    /// Whether to enable bootstrap dexes
    #[arg(long = "enable-bootstrap-dexes", default_value_t = false)]
    enable_bootstrap_dexes: bool,

    /// Number of hash buckets for root-module secondary dex packing (1 = legacy sequential)
    #[arg(
        long = "stable-secondary-buckets",
        default_value_t = DEFAULT_STABLE_SECONDARY_BUCKETS
    )]
    stable_secondary_buckets: usize,

    /// Output dex plan JSON file
    #[arg(long = "output", required = true)]
    output: PathBuf,
}

/// Deserializes a JSON string as `Cow::Borrowed` whenever it contains no escape sequences,
/// falling back to `Cow::Owned` only when `serde_json` must unescape.
///
/// Unlike serde's blanket `Deserialize` impl for `Cow<'a, str>` (which always calls
/// `deserialize_string` and allocates), calling `deserialize_str` directly lets `serde_json`
/// invoke `visit_borrowed_str` inside sequences, map keys, and map values.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct BorrowedStr<'a>(Cow<'a, str>);

impl<'de: 'a, 'a> Deserialize<'de> for BorrowedStr<'a> {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct BorrowedStrVisitor;

        impl<'de> Visitor<'de> for BorrowedStrVisitor {
            type Value = BorrowedStr<'de>;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a string")
            }

            fn visit_borrowed_str<E>(self, v: &'de str) -> std::result::Result<Self::Value, E> {
                Ok(BorrowedStr(Cow::Borrowed(v)))
            }

            fn visit_str<E>(self, v: &str) -> std::result::Result<Self::Value, E> {
                Ok(BorrowedStr(Cow::Owned(v.to_owned())))
            }

            fn visit_string<E>(self, v: String) -> std::result::Result<Self::Value, E> {
                Ok(BorrowedStr(Cow::Owned(v)))
            }
        }

        deserializer.deserialize_str(BorrowedStrVisitor)
    }
}

fn deserialize_borrowed_cow_vec<'de, D>(
    deserializer: D,
) -> std::result::Result<Vec<Cow<'de, str>>, D::Error>
where
    D: Deserializer<'de>,
{
    struct VecVisitor;

    impl<'de> Visitor<'de> for VecVisitor {
        type Value = Vec<Cow<'de, str>>;

        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter.write_str("a sequence of strings")
        }

        fn visit_seq<A>(self, mut seq: A) -> std::result::Result<Self::Value, A::Error>
        where
            A: SeqAccess<'de>,
        {
            let mut out = Vec::with_capacity(seq.size_hint().unwrap_or(0));
            while let Some(s) = seq.next_element::<BorrowedStr<'de>>()? {
                out.push(s.0);
            }
            Ok(out)
        }
    }

    deserializer.deserialize_seq(VecVisitor)
}

fn deserialize_borrowed_cow_ref_map<'de, D>(
    deserializer: D,
) -> std::result::Result<FxHashMap<Cow<'de, str>, [i64; 3]>, D::Error>
where
    D: Deserializer<'de>,
{
    struct RefMapVisitor;

    impl<'de> Visitor<'de> for RefMapVisitor {
        type Value = FxHashMap<Cow<'de, str>, [i64; 3]>;

        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter.write_str("a map of class names to [method, field, type] ref counts")
        }

        fn visit_map<A>(self, mut map: A) -> std::result::Result<Self::Value, A::Error>
        where
            A: MapAccess<'de>,
        {
            let mut out = FxHashMap::with_capacity_and_hasher(
                map.size_hint().unwrap_or(0),
                Default::default(),
            );
            while let Some((k, v)) = map.next_entry::<BorrowedStr<'de>, [i64; 3]>()? {
                out.insert(k.0, v);
            }
            Ok(out)
        }
    }

    deserializer.deserialize_map(RefMapVisitor)
}

fn parse_filter_dex_batch<'a>(
    raw: &'a str,
) -> serde_json::Result<FxHashMap<Cow<'a, str>, FilterDexInfo<'a>>> {
    let mut de = serde_json::Deserializer::from_str(raw);
    struct BatchMapVisitor;

    impl<'de> Visitor<'de> for BatchMapVisitor {
        type Value = FxHashMap<Cow<'de, str>, FilterDexInfo<'de>>;

        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter.write_str("a filter_dex batch JSON object")
        }

        fn visit_map<A>(self, mut map: A) -> std::result::Result<Self::Value, A::Error>
        where
            A: MapAccess<'de>,
        {
            let mut out = FxHashMap::with_capacity_and_hasher(
                map.size_hint().unwrap_or(0),
                Default::default(),
            );
            while let Some((k, v)) = map.next_entry::<BorrowedStr<'de>, FilterDexInfo<'de>>()? {
                out.insert(k.0, v);
            }
            Ok(out)
        }
    }

    let result = de.deserialize_map(BatchMapVisitor)?;
    de.end()?;
    Ok(result)
}

fn parse_lib_metadata<'a>(
    raw: &'a str,
) -> serde_json::Result<IndexMap<Cow<'a, str>, Cow<'a, str>>> {
    let mut de = serde_json::Deserializer::from_str(raw);
    struct LibMetaVisitor;

    impl<'de> Visitor<'de> for LibMetaVisitor {
        type Value = IndexMap<Cow<'de, str>, Cow<'de, str>>;

        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter.write_str("a lib metadata JSON object")
        }

        fn visit_map<A>(self, mut map: A) -> std::result::Result<Self::Value, A::Error>
        where
            A: MapAccess<'de>,
        {
            let mut out = IndexMap::with_capacity(map.size_hint().unwrap_or(0));
            while let Some((k, v)) = map.next_entry::<BorrowedStr<'de>, BorrowedStr<'de>>()? {
                out.insert(k.0, v.0);
            }
            Ok(out)
        }
    }

    let result = de.deserialize_map(LibMetaVisitor)?;
    de.end()?;
    Ok(result)
}

/// Inline storage for the common single-class dex unit (~90%+ of all units),
/// avoiding ~850k heap `Vec` allocations on large APKs.
#[derive(Debug, Clone)]
enum UnitClasses<'a> {
    Empty,
    One(Cow<'a, str>),
    Many(Vec<Cow<'a, str>>),
}

impl<'a> UnitClasses<'a> {
    fn is_empty(&self) -> bool {
        matches!(self, Self::Empty)
    }

    fn extend_into(self, out: &mut Vec<Cow<'a, str>>) {
        match self {
            Self::Empty => {}
            Self::One(s) => out.push(s),
            Self::Many(mut v) => {
                if out.is_empty() {
                    *out = v;
                } else {
                    out.append(&mut v);
                }
            }
        }
    }

    fn into_vec(self) -> Vec<Cow<'a, str>> {
        match self {
            Self::Empty => Vec::new(),
            Self::One(s) => vec![s],
            Self::Many(v) => v,
        }
    }
}

/// An encoded dex unit as written by `filter_dex.py`:
/// `[weight_estimate, method_ref_count, field_ref_count, type_ref_count, primary, class_name, ...]`
#[derive(Debug, Clone)]
struct EncodedDexUnit<'a> {
    weight_estimate: i64,
    method_ref_count: i64,
    field_ref_count: i64,
    type_ref_count: i64,
    primary: bool,
    class_names: UnitClasses<'a>,
}

impl<'de: 'a, 'a> Deserialize<'de> for EncodedDexUnit<'a> {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct UnitVisitor<'a>(std::marker::PhantomData<&'a ()>);

        impl<'de: 'a, 'a> Visitor<'de> for UnitVisitor<'a> {
            type Value = EncodedDexUnit<'a>;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str(
                    "an encoded dex unit array [weight, method, field, type, primary, class...]",
                )
            }

            fn visit_seq<A>(self, mut seq: A) -> std::result::Result<Self::Value, A::Error>
            where
                A: SeqAccess<'de>,
            {
                let weight_estimate = seq
                    .next_element()?
                    .ok_or_else(|| de::Error::invalid_length(0, &self))?;
                let method_ref_count = seq
                    .next_element()?
                    .ok_or_else(|| de::Error::invalid_length(1, &self))?;
                let field_ref_count = seq
                    .next_element()?
                    .ok_or_else(|| de::Error::invalid_length(2, &self))?;
                let type_ref_count = seq
                    .next_element()?
                    .ok_or_else(|| de::Error::invalid_length(3, &self))?;
                let primary = seq
                    .next_element()?
                    .ok_or_else(|| de::Error::invalid_length(4, &self))?;
                let class_names = match seq.next_element::<BorrowedStr<'de>>()? {
                    None => UnitClasses::Empty,
                    Some(first) => match seq.next_element::<BorrowedStr<'de>>()? {
                        None => UnitClasses::One(first.0),
                        Some(second) => {
                            let mut v = Vec::with_capacity(4);
                            v.push(first.0);
                            v.push(second.0);
                            while let Some(name) = seq.next_element::<BorrowedStr<'de>>()? {
                                v.push(name.0);
                            }
                            UnitClasses::Many(v)
                        }
                    },
                };
                Ok(EncodedDexUnit {
                    weight_estimate,
                    method_ref_count,
                    field_ref_count,
                    type_ref_count,
                    primary,
                    class_names,
                })
            }
        }

        deserializer.deserialize_seq(UnitVisitor(std::marker::PhantomData))
    }
}

#[derive(Debug, Deserialize)]
struct FilterDexInfo<'a> {
    #[serde(borrow)]
    dex_units: Option<Vec<EncodedDexUnit<'a>>>,
    #[serde(default, borrow, deserialize_with = "deserialize_borrowed_cow_vec")]
    primary_dex_class_names: Vec<Cow<'a, str>>,
    #[serde(default, borrow, deserialize_with = "deserialize_borrowed_cow_vec")]
    secondary_dex_class_names: Vec<Cow<'a, str>>,
    #[serde(default, borrow)]
    weight_estimate: Cow<'a, str>,
    #[serde(default, borrow)]
    method_ref_count: Cow<'a, str>,
    #[serde(default, borrow)]
    field_ref_count: Cow<'a, str>,
    #[serde(default, borrow)]
    type_ref_count: Cow<'a, str>,
    #[serde(default, borrow, deserialize_with = "deserialize_borrowed_cow_ref_map")]
    class_ref_counts: FxHashMap<Cow<'a, str>, [i64; 3]>,
}

#[derive(Debug, Serialize)]
struct ModuleMetadataEntry {
    canary_class_name: String,
    module_deps: Vec<String>,
}

#[derive(Debug)]
struct DexEntry<'a> {
    id: &'a str,
    class_names: Vec<Cow<'a, str>>,
}

type DexGroup<'a> = Vec<DexEntry<'a>>;

#[derive(Debug, Default)]
struct GroupAccumulator<'a> {
    groups: Vec<DexGroup<'a>>,
    current_size: i64,
    current_method_refs: i64,
    current_field_refs: i64,
    current_type_refs: i64,
    has_active: bool,
}

impl<'a> GroupAccumulator<'a> {
    fn start_new_group(&mut self) {
        self.current_size = 0;
        self.current_method_refs = 0;
        self.current_field_refs = 0;
        self.current_type_refs = 0;
        self.has_active = false;
    }

    fn assign_to_dex(
        &mut self,
        lib_id: &'a str,
        weight_estimate: i64,
        dex_class_names: Vec<Cow<'a, str>>,
        dex_weight_limit: Option<i64>,
        method_ref_count: i64,
        field_ref_count: i64,
        type_ref_count: i64,
        reserved_types: i64,
    ) {
        if dex_class_names.is_empty() {
            return;
        }
        let should_start_new = match dex_weight_limit {
            Some(limit) => {
                self.current_size + weight_estimate > limit
                    || self.current_method_refs + method_ref_count > DEX_REF_LIMIT
                    || self.current_field_refs + field_ref_count > DEX_REF_LIMIT
                    || self.current_type_refs + type_ref_count + reserved_types > DEX_REF_LIMIT
            }
            None => false,
        };
        if should_start_new {
            self.start_new_group();
        }
        if !self.has_active {
            self.groups.push(Vec::new());
            self.has_active = true;
        }
        self.current_size += weight_estimate;
        self.current_method_refs += method_ref_count;
        self.current_field_refs += field_ref_count;
        self.current_type_refs += type_ref_count;
        self.groups
            .last_mut()
            .expect("should have an active group after start_new_group")
            .push(DexEntry {
                id: lib_id,
                class_names: dex_class_names,
            });
    }

    fn organize_lib(
        &mut self,
        lib_id: &'a str,
        weight_estimate: i64,
        dex_class_names: Vec<Cow<'a, str>>,
        dex_weight_limit: Option<i64>,
        method_ref_count: i64,
        field_ref_count: i64,
        type_ref_count: i64,
        class_ref_counts: &FxHashMap<Cow<'a, str>, [i64; 3]>,
        reserved_types: i64,
    ) {
        if dex_class_names.is_empty() {
            return;
        }
        let is_oversized = match dex_weight_limit {
            Some(limit) => {
                weight_estimate > limit
                    || method_ref_count > DEX_REF_LIMIT
                    || field_ref_count > DEX_REF_LIMIT
                    || type_ref_count > DEX_REF_LIMIT
            }
            None => false,
        };
        if is_oversized {
            for chunk in chunk_oversized_lib(
                &dex_class_names,
                weight_estimate,
                [method_ref_count, field_ref_count, type_ref_count],
                dex_weight_limit,
                class_ref_counts,
                reserved_types,
            ) {
                self.assign_to_dex(
                    lib_id,
                    weight_estimate,
                    chunk,
                    dex_weight_limit,
                    method_ref_count,
                    field_ref_count,
                    type_ref_count,
                    reserved_types,
                );
            }
        } else {
            self.assign_to_dex(
                lib_id,
                weight_estimate,
                dex_class_names,
                dex_weight_limit,
                method_ref_count,
                field_ref_count,
                type_ref_count,
                reserved_types,
            );
        }
    }

    fn organize_dex_units(
        &mut self,
        lib_id: &'a str,
        dex_units: Vec<EncodedDexUnit<'a>>,
        dex_weight_limit: Option<i64>,
        reserved_types: i64,
    ) -> anyhow::Result<()> {
        if dex_units.is_empty() {
            return Ok(());
        }
        let type_limit = DEX_REF_LIMIT - reserved_types;
        let mut grouped_in_current = false;

        for unit in dex_units {
            if unit.method_ref_count > DEX_REF_LIMIT {
                bail!(
                    "Indivisible dex unit in {} ({:?}) exceeds DEX 64K method_ref_count limit: {} > {}",
                    lib_id,
                    unit.class_names,
                    unit.method_ref_count,
                    DEX_REF_LIMIT
                );
            }
            if unit.field_ref_count > DEX_REF_LIMIT {
                bail!(
                    "Indivisible dex unit in {} ({:?}) exceeds DEX 64K field_ref_count limit: {} > {}",
                    lib_id,
                    unit.class_names,
                    unit.field_ref_count,
                    DEX_REF_LIMIT
                );
            }
            if unit.type_ref_count > type_limit {
                bail!(
                    "Indivisible dex unit in {} ({:?}) exceeds DEX 64K type_ref_count limit: {} > {}",
                    lib_id,
                    unit.class_names,
                    unit.type_ref_count,
                    type_limit
                );
            }
            if unit.class_names.is_empty() {
                continue;
            }
            let should_start_new = match dex_weight_limit {
                Some(limit) => {
                    self.current_size + unit.weight_estimate > limit
                        || self.current_method_refs + unit.method_ref_count > DEX_REF_LIMIT
                        || self.current_field_refs + unit.field_ref_count > DEX_REF_LIMIT
                        || self.current_type_refs + unit.type_ref_count + reserved_types
                            > DEX_REF_LIMIT
                }
                None => false,
            };
            if should_start_new {
                self.start_new_group();
                grouped_in_current = false;
            }
            if !self.has_active {
                self.groups.push(Vec::new());
                self.has_active = true;
            }
            self.current_size += unit.weight_estimate;
            self.current_method_refs += unit.method_ref_count;
            self.current_field_refs += unit.field_ref_count;
            self.current_type_refs += unit.type_ref_count;

            let active_group = self
                .groups
                .last_mut()
                .expect("should have an active group after start_new_group");
            if !grouped_in_current {
                active_group.push(DexEntry {
                    id: lib_id,
                    class_names: unit.class_names.into_vec(),
                });
                grouped_in_current = true;
            } else {
                unit.class_names.extend_into(
                    &mut active_group
                        .last_mut()
                        .expect("should have a last entry when grouped_in_current is true")
                        .class_names,
                );
            }
        }
        Ok(())
    }
}

fn split_to_fit<'a>(
    chunk: &[Cow<'a, str>],
    class_ref_counts: &FxHashMap<Cow<'a, str>, [i64; 3]>,
    reserved_types: i64,
) -> Vec<Vec<Cow<'a, str>>> {
    let limits = [DEX_REF_LIMIT, DEX_REF_LIMIT, DEX_REF_LIMIT - reserved_types];
    let mut runs: Vec<Vec<Cow<'a, str>>> = Vec::new();
    let mut totals = [0i64; 3];
    for name in chunk {
        let counts = class_ref_counts[name];
        if !runs.is_empty()
            && totals[0] + counts[0] <= limits[0]
            && totals[1] + counts[1] <= limits[1]
            && totals[2] + counts[2] <= limits[2]
        {
            runs.last_mut()
                .expect("should have an active run after push")
                .push(name.clone());
            totals[0] += counts[0];
            totals[1] += counts[1];
            totals[2] += counts[2];
        } else {
            runs.push(vec![name.clone()]);
            totals = counts;
        }
    }
    runs
}

fn chunk_oversized_lib<'a>(
    dex_class_names: &[Cow<'a, str>],
    weight_estimate: i64,
    ref_counts: [i64; 3],
    dex_weight_limit: Option<i64>,
    class_ref_counts: &FxHashMap<Cow<'a, str>, [i64; 3]>,
    reserved_types: i64,
) -> Vec<Vec<Cow<'a, str>>> {
    let num_classes = dex_class_names.len();
    let mut chunks: f64 = match dex_weight_limit {
        Some(limit) if limit > 0 => (weight_estimate as f64) / (limit as f64),
        _ => 1.0,
    };
    for &r in &ref_counts {
        if r > DEX_REF_LIMIT {
            let ratio = (r as f64) / (DEX_REF_LIMIT as f64);
            if ratio > chunks {
                chunks = ratio;
            }
        }
    }
    if chunks < 1.0 {
        chunks = 1.0;
    }
    let chunk_size = (((num_classes as f64) / chunks).floor() as usize).max(1);
    let chunked: Vec<Vec<Cow<'a, str>>> = dex_class_names
        .chunks(chunk_size)
        .map(|s| s.to_vec())
        .collect();

    let max_ref = ref_counts[0].max(ref_counts[1]).max(ref_counts[2]);
    if max_ref <= DEX_REF_LIMIT
        || !dex_class_names
            .iter()
            .all(|n| class_ref_counts.contains_key(n))
    {
        return chunked;
    }
    let mut out = Vec::new();
    for chunk in chunked {
        out.extend(split_to_fit(&chunk, class_ref_counts, reserved_types));
    }
    out
}

#[derive(Debug, Default)]
struct ModuleAccumulators<'a> {
    primary: GroupAccumulator<'a>,
    secondary: GroupAccumulator<'a>,
}

#[derive(Debug, Serialize)]
struct FlatGroup<'a> {
    lib_ids: Vec<&'a str>,
    class_names: Vec<Cow<'a, str>>,
}

fn flatten_one_group<'a>(group: DexGroup<'a>) -> FlatGroup<'a> {
    let mut seen: IndexSet<&'a str> = IndexSet::with_capacity(group.len());
    let total_classes: usize = group.iter().map(|e| e.class_names.len()).sum();
    let mut class_names = Vec::with_capacity(total_classes);
    for entry in group {
        seen.insert(entry.id);
        class_names.extend(entry.class_names);
    }
    FlatGroup {
        lib_ids: seen.into_iter().collect(),
        class_names,
    }
}

fn parse_module_graph(
    module_graph_path: Option<&Path>,
) -> anyhow::Result<(
    FxHashMap<String, String>,
    IndexMap<String, ModuleMetadataEntry>,
)> {
    let Some(path) = module_graph_path else {
        return Ok((FxHashMap::default(), IndexMap::new()));
    };
    let contents = std::fs::read_to_string(path)
        .with_context(|| format!("Failed to read module graph {}", path.display()))?;
    if contents.trim().is_empty() {
        bail!("Empty module graph {}", path.display());
    }
    let lines: Vec<&str> = contents.split('\n').collect();
    let module_count: usize = lines[0]
        .parse()
        .with_context(|| format!("Invalid module count {:?}", lines[0]))?;
    let module_infos = lines.get(1..=module_count).with_context(|| {
        format!(
            "Module graph {} declares {} modules but only has {} lines",
            path.display(),
            module_count,
            lines.len()
        )
    })?;
    let target_to_module_lines = if lines.len() > module_count + 1 {
        &lines[module_count + 1..]
    } else {
        &[]
    };

    let mut module_metadata = IndexMap::with_capacity(module_count);
    for line in module_infos {
        let mut parts = line.split(' ');
        let module_name = parts
            .next()
            .context("Missing module name in module graph")?
            .to_owned();
        let canary_class_name = parts
            .next()
            .context("Missing canary class name in module graph")?
            .to_owned();
        let module_deps: Vec<String> = parts
            .filter(|dep| !dep.is_empty())
            .map(str::to_owned)
            .collect();
        module_metadata.insert(
            module_name,
            ModuleMetadataEntry {
                canary_class_name,
                module_deps,
            },
        );
    }

    let mut target_to_module = FxHashMap::default();
    for line in target_to_module_lines {
        if line.is_empty() {
            continue;
        }
        let Some((target, module)) = line.split_once(' ') else {
            bail!("Malformed target-to-module line {:?}", line);
        };
        target_to_module.insert(target.to_owned(), module.to_owned());
    }

    Ok((target_to_module, module_metadata))
}

/// Emits bucket groups layer-by-layer (all full base layers `0..min_depth` first, then
/// sparse tail layers). Because secondary DEX numbering (`secondary-1..N.dex`) must remain
/// contiguous without empty holes, full base layers stay index-invariant even when a bucket
/// grows by a shard, while only the sparse tail layers absorb bucket-depth changes.
fn interleave_bucket_groups<'a>(buckets: Vec<GroupAccumulator<'a>>) -> Vec<DexGroup<'a>> {
    let total_groups: usize = buckets.iter().map(|b| b.groups.len()).sum();
    let max_layers = buckets.iter().map(|b| b.groups.len()).max().unwrap_or(0);
    let mut bucket_iters: Vec<std::vec::IntoIter<DexGroup<'a>>> =
        buckets.into_iter().map(|b| b.groups.into_iter()).collect();
    let mut out = Vec::with_capacity(total_groups);
    for _ in 0..max_layers {
        for iter in &mut bucket_iters {
            if let Some(group) = iter.next() {
                out.push(group);
            }
        }
    }
    out
}

fn sort_pre_dexed_files<'a>(
    mut filter_dex_data: FxHashMap<Cow<'a, str>, FilterDexInfo<'a>>,
    lib_metadata: &'a IndexMap<Cow<'a, str>, Cow<'a, str>>,
    target_to_module: &'a FxHashMap<String, String>,
    weight_limit: i64,
    enable_bootstrap_dexes: bool,
    stable_secondary_buckets: usize,
) -> anyhow::Result<IndexMap<&'a str, ModuleAccumulators<'a>>> {
    let mut sorted_inputs: IndexMap<&'a str, ModuleAccumulators<'a>> = IndexMap::new();
    let primary_limit = if enable_bootstrap_dexes {
        Some(weight_limit)
    } else {
        None
    };

    let (root_lib_count, estimated_root_secondary_shards) = if stable_secondary_buckets > 1 {
        let mut count = 0usize;
        let mut total_weight = 0i64;
        let mut total_method_refs = 0i64;
        let mut total_field_refs = 0i64;
        let mut total_type_refs = 0i64;
        for (id, target) in lib_metadata {
            let Some(info) = filter_dex_data.get(id.as_ref()) else {
                continue;
            };
            let is_root = target_to_module
                .get(target.as_ref())
                .map(String::as_str)
                .unwrap_or(ROOT_MODULE)
                == ROOT_MODULE;
            if !is_root {
                continue;
            }
            count += 1;
            if let Some(units) = &info.dex_units {
                for unit in units {
                    if !unit.primary {
                        total_weight = total_weight.saturating_add(unit.weight_estimate.max(0));
                        total_method_refs =
                            total_method_refs.saturating_add(unit.method_ref_count.max(0));
                        total_field_refs =
                            total_field_refs.saturating_add(unit.field_ref_count.max(0));
                        total_type_refs =
                            total_type_refs.saturating_add(unit.type_ref_count.max(0));
                    }
                }
            } else if !info.secondary_dex_class_names.is_empty() {
                total_weight = total_weight
                    .saturating_add(info.weight_estimate.parse::<i64>().unwrap_or(0).max(0));
                total_method_refs = total_method_refs
                    .saturating_add(info.method_ref_count.parse::<i64>().unwrap_or(0).max(0));
                total_field_refs = total_field_refs
                    .saturating_add(info.field_ref_count.parse::<i64>().unwrap_or(0).max(0));
                total_type_refs = total_type_refs
                    .saturating_add(info.type_ref_count.parse::<i64>().unwrap_or(0).max(0));
            }
        }
        let type_budget = (DEX_REF_LIMIT - CANARY_TYPE_REF_COUNT).max(1);
        let by_weight = if weight_limit > 0 {
            total_weight / weight_limit
        } else {
            0
        };
        let estimated = by_weight
            .max(total_method_refs / DEX_REF_LIMIT)
            .max(total_field_refs / DEX_REF_LIMIT)
            .max(total_type_refs / type_budget);
        (count, estimated)
    } else {
        (0, 0)
    };
    let min_shards = (stable_secondary_buckets.saturating_mul(MIN_SHARDS_PER_STABLE_BUCKET)) as i64;
    let use_stable_buckets = stable_secondary_buckets > 1
        && root_lib_count >= MIN_LIBS_FOR_STABLE_BUCKETS
        && estimated_root_secondary_shards >= min_shards;
    let mut root_secondary_buckets: Vec<GroupAccumulator<'a>> = if use_stable_buckets {
        (0..stable_secondary_buckets)
            .map(|_| GroupAccumulator::default())
            .collect()
    } else {
        Vec::new()
    };

    for (identifier, owner_target) in lib_metadata {
        let id_str: &'a str = identifier.as_ref();
        let Some(filter_info) = filter_dex_data.remove(id_str) else {
            continue;
        };
        let module: &'a str = target_to_module
            .get(owner_target.as_ref())
            .map(String::as_str)
            .unwrap_or(ROOT_MODULE);
        let is_root = module == ROOT_MODULE;

        let acc = sorted_inputs
            .entry(module)
            .or_insert_with(ModuleAccumulators::default);

        let secondary_target = if is_root && use_stable_buckets {
            let bucket = stable_bucket_index(owner_target.as_ref(), stable_secondary_buckets);
            &mut root_secondary_buckets[bucket]
        } else {
            &mut acc.secondary
        };

        if let Some(units) = filter_info.dex_units {
            let mut primary_units = Vec::new();
            let mut secondary_units = Vec::new();
            for unit in units {
                if unit.primary {
                    primary_units.push(unit);
                } else {
                    secondary_units.push(unit);
                }
            }
            if !is_root {
                secondary_units.extend(primary_units);
                primary_units = Vec::new();
            }
            acc.primary
                .organize_dex_units(id_str, primary_units, primary_limit, 0)?;
            secondary_target.organize_dex_units(
                id_str,
                secondary_units,
                Some(weight_limit),
                CANARY_TYPE_REF_COUNT,
            )?;
            continue;
        }

        let mut primary_dex_class_names = filter_info.primary_dex_class_names;
        let mut secondary_dex_class_names = filter_info.secondary_dex_class_names;
        let weight_estimate: i64 = filter_info.weight_estimate.parse().with_context(|| {
            format!(
                "Invalid weight_estimate {:?} for {}",
                filter_info.weight_estimate, id_str
            )
        })?;
        let lib_method_refs: i64 = filter_info.method_ref_count.parse().with_context(|| {
            format!(
                "Invalid method_ref_count {:?} for {}",
                filter_info.method_ref_count, id_str
            )
        })?;
        let lib_field_refs: i64 = filter_info.field_ref_count.parse().with_context(|| {
            format!(
                "Invalid field_ref_count {:?} for {}",
                filter_info.field_ref_count, id_str
            )
        })?;
        let lib_type_refs: i64 = filter_info.type_ref_count.parse().with_context(|| {
            format!(
                "Invalid type_ref_count {:?} for {}",
                filter_info.type_ref_count, id_str
            )
        })?;

        if !primary_dex_class_names.is_empty() && !is_root {
            secondary_dex_class_names.extend(primary_dex_class_names);
            primary_dex_class_names = Vec::new();
        }

        acc.primary.organize_lib(
            id_str,
            weight_estimate,
            primary_dex_class_names,
            primary_limit,
            lib_method_refs,
            lib_field_refs,
            lib_type_refs,
            &filter_info.class_ref_counts,
            0,
        );
        secondary_target.organize_lib(
            id_str,
            weight_estimate,
            secondary_dex_class_names,
            Some(weight_limit),
            lib_method_refs,
            lib_field_refs,
            lib_type_refs,
            &filter_info.class_ref_counts,
            CANARY_TYPE_REF_COUNT,
        );
    }

    if use_stable_buckets {
        if let Some(root_acc) = sorted_inputs.get_mut(ROOT_MODULE) {
            root_acc.secondary.groups = interleave_bucket_groups(root_secondary_buckets);
        }
    }

    Ok(sorted_inputs)
}

fn run(args: Args) -> anyhow::Result<()> {
    let num_threads = std::thread::available_parallelism().map_or(8, |n| n.get().clamp(1, 16));
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(num_threads)
        .build()
        .context("Failed to initialize rayon thread pool")?;

    // Read all raw JSON files into owned buffers first so deserialized structs can
    // borrow `&str` slices directly without allocating ~1M individual Strings.
    let (batch_buffers_res, meta_and_graph_res) = pool.install(|| {
        rayon::join(
            || {
                args.filter_dex_outputs
                    .par_iter()
                    .map(|p| {
                        std::fs::read_to_string(p).with_context(|| {
                            format!("Failed to read filter_dex output {}", p.display())
                        })
                    })
                    .collect::<anyhow::Result<Vec<String>>>()
            },
            || -> anyhow::Result<(
                String,
                FxHashMap<String, String>,
                IndexMap<String, ModuleMetadataEntry>,
            )> {
                let meta_str = std::fs::read_to_string(&args.lib_metadata).with_context(|| {
                    format!("Failed to read lib metadata {}", args.lib_metadata.display())
                })?;
                let (target_to_module, module_metadata) =
                    parse_module_graph(args.module_graph.as_deref())?;
                Ok((meta_str, target_to_module, module_metadata))
            },
        )
    });

    let batch_buffers = batch_buffers_res?;
    let (meta_str, target_to_module, module_metadata) = meta_and_graph_res?;

    let (parsed_batches_res, lib_metadata_res) = pool.install(|| {
        rayon::join(
            || {
                batch_buffers
                    .par_iter()
                    .enumerate()
                    .map(|(idx, buf)| {
                        parse_filter_dex_batch(buf).with_context(|| {
                            format!(
                                "Failed to parse filter_dex JSON {}",
                                args.filter_dex_outputs[idx].display()
                            )
                        })
                    })
                    .collect::<anyhow::Result<Vec<_>>>()
            },
            || -> anyhow::Result<IndexMap<Cow<'_, str>, Cow<'_, str>>> {
                parse_lib_metadata(&meta_str).with_context(|| {
                    format!(
                        "Failed to parse lib metadata {}",
                        args.lib_metadata.display()
                    )
                })
            },
        )
    });

    let parsed_batches = parsed_batches_res?;
    let lib_metadata = lib_metadata_res?;

    let total_entries: usize = parsed_batches.iter().map(FxHashMap::len).sum();
    let mut merged_filter_data =
        FxHashMap::with_capacity_and_hasher(total_entries, Default::default());
    for batch in parsed_batches {
        merged_filter_data.extend(batch);
    }

    let sorted_inputs = sort_pre_dexed_files(
        merged_filter_data,
        &lib_metadata,
        &target_to_module,
        args.weight_limit,
        args.enable_bootstrap_dexes,
        args.stable_secondary_buckets.max(1),
    )?;

    let serialized_modules: Vec<(&str, Vec<Vec<u8>>, Vec<Vec<u8>>)> = pool.install(|| {
        sorted_inputs
            .into_iter()
            .map(
                |(module, acc)| -> anyhow::Result<(&str, Vec<Vec<u8>>, Vec<Vec<u8>>)> {
                    let (primary_chunks, secondary_chunks) = rayon::join(
                        || {
                            acc.primary
                                .groups
                                .into_par_iter()
                                .map(|g| serde_json::to_vec(&flatten_one_group(g)))
                                .collect::<std::result::Result<Vec<_>, _>>()
                        },
                        || {
                            acc.secondary
                                .groups
                                .into_par_iter()
                                .map(|g| serde_json::to_vec(&flatten_one_group(g)))
                                .collect::<std::result::Result<Vec<_>, _>>()
                        },
                    );
                    Ok((module, primary_chunks?, secondary_chunks?))
                },
            )
            .collect::<anyhow::Result<Vec<_>>>()
    })?;

    let out_file = File::create(&args.output)
        .with_context(|| format!("Failed to create output {}", args.output.display()))?;
    let mut writer = BufWriter::with_capacity(8 * 1024 * 1024, out_file);
    writer.write_all(b"{\"modules\":[")?;
    for (m_idx, (module, primary_chunks, secondary_chunks)) in serialized_modules.iter().enumerate()
    {
        if m_idx > 0 {
            writer.write_all(b",")?;
        }
        writer.write_all(b"{\"module\":")?;
        serde_json::to_writer(&mut writer, module)?;
        writer.write_all(b",\"primary_groups\":[")?;
        for (i, chunk) in primary_chunks.iter().enumerate() {
            if i > 0 {
                writer.write_all(b",")?;
            }
            writer.write_all(chunk)?;
        }
        writer.write_all(b"],\"secondary_groups\":[")?;
        for (i, chunk) in secondary_chunks.iter().enumerate() {
            if i > 0 {
                writer.write_all(b",")?;
            }
            writer.write_all(chunk)?;
        }
        writer.write_all(b"]}")?;
    }
    writer.write_all(b"],\"module_metadata\":")?;
    serde_json::to_writer(&mut writer, &module_metadata)?;
    writer.write_all(b"}")?;
    writer
        .flush()
        .with_context(|| format!("Failed to flush dex plan {}", args.output.display()))?;
    Ok(())
}

fn main() -> anyhow::Result<()> {
    let expanded_args = argfile::expand_args(argfile::parse_fromfile, argfile::PREFIX)?;
    let args = Args::parse_from(expanded_args);
    run(args)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unit<'a>(
        weight: i64,
        methods: i64,
        fields: i64,
        types: i64,
        primary: bool,
        classes: &[&'a str],
    ) -> EncodedDexUnit<'a> {
        let class_names = match classes {
            [] => UnitClasses::Empty,
            [single] => UnitClasses::One(Cow::Borrowed(*single)),
            many => UnitClasses::Many(many.iter().map(|s| Cow::Borrowed(*s)).collect()),
        };
        EncodedDexUnit {
            weight_estimate: weight,
            method_ref_count: methods,
            field_ref_count: fields,
            type_ref_count: types,
            primary,
            class_names,
        }
    }

    #[test]
    fn test_dex_units_packing_and_split() {
        let mut filter = FxHashMap::default();
        filter.insert(
            Cow::Borrowed("lib1"),
            FilterDexInfo {
                dex_units: Some(vec![
                    unit(100, 10, 10, 10, true, &["a/P.class"]),
                    unit(600, 10, 10, 10, false, &["a/S1.class", "a/S1$0.class"]),
                    unit(600, 10, 10, 10, false, &["a/S2.class"]),
                ]),
                primary_dex_class_names: vec![],
                secondary_dex_class_names: vec![],
                weight_estimate: Cow::Borrowed(""),
                method_ref_count: Cow::Borrowed(""),
                field_ref_count: Cow::Borrowed(""),
                type_ref_count: Cow::Borrowed(""),
                class_ref_counts: FxHashMap::default(),
            },
        );
        let mut meta = IndexMap::new();
        meta.insert(Cow::Borrowed("lib1"), Cow::Borrowed("//t:lib1"));
        let t2m = FxHashMap::default();

        let sorted =
            sort_pre_dexed_files(filter, &meta, &t2m, 1000, false, 1).expect("sort failed");
        let root = &sorted[ROOT_MODULE];
        assert_eq!(root.primary.groups.len(), 1);
        assert_eq!(root.secondary.groups.len(), 2);
        assert_eq!(
            root.secondary.groups[0][0].class_names,
            vec![Cow::Borrowed("a/S1.class"), Cow::Borrowed("a/S1$0.class")]
        );
        assert_eq!(
            root.secondary.groups[1][0].class_names,
            vec![Cow::Borrowed("a/S2.class")]
        );
    }

    #[test]
    fn test_indivisible_unit_over_64k_rejected() {
        let mut filter = FxHashMap::default();
        filter.insert(
            Cow::Borrowed("lib1"),
            FilterDexInfo {
                dex_units: Some(vec![unit(100, 65537, 10, 10, false, &["a/Huge.class"])]),
                primary_dex_class_names: vec![],
                secondary_dex_class_names: vec![],
                weight_estimate: Cow::Borrowed(""),
                method_ref_count: Cow::Borrowed(""),
                field_ref_count: Cow::Borrowed(""),
                type_ref_count: Cow::Borrowed(""),
                class_ref_counts: FxHashMap::default(),
            },
        );
        let mut meta = IndexMap::new();
        meta.insert(Cow::Borrowed("lib1"), Cow::Borrowed("//t:lib1"));
        let t2m = FxHashMap::default();
        let err = sort_pre_dexed_files(filter, &meta, &t2m, 1000, false, 1).unwrap_err();
        assert!(err.to_string().contains("method_ref_count"));
    }

    #[test]
    fn test_canary_type_ref_budget_triggers_split() {
        let mut filter = FxHashMap::default();
        filter.insert(
            Cow::Borrowed("lib1"),
            FilterDexInfo {
                dex_units: Some(vec![
                    unit(100, 10, 10, 65534, false, &["a/One.class"]),
                    unit(100, 10, 10, 1, false, &["a/Two.class"]),
                ]),
                primary_dex_class_names: vec![],
                secondary_dex_class_names: vec![],
                weight_estimate: Cow::Borrowed(""),
                method_ref_count: Cow::Borrowed(""),
                field_ref_count: Cow::Borrowed(""),
                type_ref_count: Cow::Borrowed(""),
                class_ref_counts: FxHashMap::default(),
            },
        );
        let mut meta = IndexMap::new();
        meta.insert(Cow::Borrowed("lib1"), Cow::Borrowed("//t:lib1"));
        let t2m = FxHashMap::default();
        let sorted =
            sort_pre_dexed_files(filter, &meta, &t2m, 10000, false, 1).expect("sort failed");
        assert_eq!(sorted[ROOT_MODULE].secondary.groups.len(), 2);
    }

    #[test]
    fn test_non_root_module_moves_primary_to_secondary() {
        let mut filter = FxHashMap::default();
        filter.insert(
            Cow::Borrowed("lib1"),
            FilterDexInfo {
                dex_units: Some(vec![
                    unit(100, 1, 1, 1, true, &["a/P.class"]),
                    unit(100, 1, 1, 1, false, &["a/S.class"]),
                ]),
                primary_dex_class_names: vec![],
                secondary_dex_class_names: vec![],
                weight_estimate: Cow::Borrowed(""),
                method_ref_count: Cow::Borrowed(""),
                field_ref_count: Cow::Borrowed(""),
                type_ref_count: Cow::Borrowed(""),
                class_ref_counts: FxHashMap::default(),
            },
        );
        let mut meta = IndexMap::new();
        meta.insert(Cow::Borrowed("lib1"), Cow::Borrowed("//t:lib1"));
        let mut t2m = FxHashMap::default();
        t2m.insert("//t:lib1".to_owned(), "voltron_mod".to_owned());

        let sorted =
            sort_pre_dexed_files(filter, &meta, &t2m, 10000, false, 1).expect("sort failed");
        let mod_acc = &sorted["voltron_mod"];
        assert!(mod_acc.primary.groups.is_empty());
        assert_eq!(mod_acc.secondary.groups.len(), 1);
        assert_eq!(
            mod_acc.secondary.groups[0][0].class_names,
            vec![Cow::Borrowed("a/S.class"), Cow::Borrowed("a/P.class")]
        );
    }

    #[test]
    fn test_parse_module_graph_without_trailing_newline() {
        let dir = std::env::temp_dir();
        let path = dir.join(format!(
            "sort_pre_dexed_module_graph_{}.txt",
            std::process::id()
        ));
        std::fs::write(
            &path,
            "1\nvoltron_mod com.example.Canary\n//a:lib1 voltron_mod\n//a:lib2 voltron_mod",
        )
        .expect("write temp module graph");
        let (target_to_module, module_metadata) =
            parse_module_graph(Some(&path)).expect("parse module graph");
        let _unused = std::fs::remove_file(&path);

        assert_eq!(module_metadata.len(), 1);
        assert_eq!(
            target_to_module.get("//a:lib1").map(String::as_str),
            Some("voltron_mod")
        );
        assert_eq!(
            target_to_module.get("//a:lib2").map(String::as_str),
            Some("voltron_mod")
        );
    }

    #[test]
    fn test_parse_module_graph_truncated_returns_error() {
        let dir = std::env::temp_dir();
        let path = dir.join(format!(
            "sort_pre_dexed_truncated_graph_{}.txt",
            std::process::id()
        ));
        std::fs::write(&path, "5\nonly_one_mod com.example.Canary\n")
            .expect("write temp truncated module graph");
        let err = parse_module_graph(Some(&path));
        let _unused = std::fs::remove_file(&path);
        assert!(err.is_err(), "truncated module graph should return Err");
    }

    #[test]
    fn test_filter_dex_batch_deserializes_escaped_json_keys() {
        let raw = r#"{"lib\u002fescaped\"id":{"dex_units":[[42,1,1,1,false,"a/B.class"]]}}"#;
        let parsed = parse_filter_dex_batch(raw).expect("escaped key must deserialize");
        let (key, info) = parsed
            .get_key_value("lib/escaped\"id")
            .expect("escaped key must be present");
        assert!(
            matches!(key, Cow::Owned(_)),
            "escaped JSON key must allocate Cow::Owned"
        );
        let units = info.dex_units.as_ref().expect("dex_units present");
        match &units[0].class_names {
            UnitClasses::One(name) => assert!(
                matches!(name, Cow::Borrowed("a/B.class")),
                "unescaped class name inside dex_units must borrow without allocating"
            ),
            other => panic!("expected UnitClasses::One, got {other:?}"),
        }
    }

    #[test]
    fn test_zero_copy_borrows_unescaped_keys_and_values() {
        let batch_raw = r#"{"lib_plain":{"dex_units":[[10,1,2,3,false,"a/One.class","a/Two.class"]]},"lib_legacy":{"secondary_dex_class_names":["b/Three.class"],"weight_estimate":"100","method_ref_count":"1","field_ref_count":"2","type_ref_count":"3","class_ref_counts":{"b/Three.class":[1,2,3]}}}"#;
        let parsed = parse_filter_dex_batch(batch_raw).expect("batch parse failed");
        let (plain_key, plain_info) = parsed
            .get_key_value("lib_plain")
            .expect("lib_plain present");
        assert!(
            matches!(plain_key, Cow::Borrowed("lib_plain")),
            "unescaped batch key must borrow"
        );
        let units = plain_info.dex_units.as_ref().expect("dex_units present");
        match &units[0].class_names {
            UnitClasses::Many(names) => {
                assert!(names.iter().all(|n| matches!(n, Cow::Borrowed(_))));
            }
            other => panic!("expected UnitClasses::Many, got {other:?}"),
        }
        let legacy_info = &parsed["lib_legacy"];
        assert!(matches!(
            legacy_info.secondary_dex_class_names[0],
            Cow::Borrowed("b/Three.class")
        ));
        let (crc_key, _) = legacy_info
            .class_ref_counts
            .get_key_value("b/Three.class")
            .expect("class_ref_counts key present");
        assert!(matches!(crc_key, Cow::Borrowed("b/Three.class")));

        let meta_raw = r#"{"lib_plain":"//app:plain","lib\u002fesc":"//app:esc\"t"}"#;
        let meta = parse_lib_metadata(meta_raw).expect("lib_metadata parse failed");
        let (k0, v0) = meta.get_index(0).expect("entry 0");
        assert!(matches!(k0, Cow::Borrowed("lib_plain")));
        assert!(matches!(v0, Cow::Borrowed("//app:plain")));
        let (k1, v1) = meta.get_index(1).expect("entry 1");
        assert!(matches!(k1, Cow::Owned(_)));
        assert!(matches!(v1, Cow::Owned(_)));
    }

    #[test]
    fn test_mobileconfig_definition_lib_ref_count_fixture_parity() {
        // Mirrors fbcode/buck2/prelude/android/tools/tests/testdata/
        // mobileconfig_definition_lib_ref_count.{txt,json} (source rev b53bf164).
        let raw_rows: &[(&str, [i64; 3])] = &[
            (
                "com/facebook/mobileconfig/MobileConfigConfigNames.class",
                [13, 4, 12],
            ),
            (
                "com/facebook/mobileconfig/MobileConfigConfigs.class",
                [29, 14, 12],
            ),
            (
                "com/facebook/mobileconfig/MobileConfigConfigsDebug.class",
                [3, 1, 4],
            ),
            (
                "com/facebook/mobileconfig/MobileConfigConstants.class",
                [2, 0, 13],
            ),
            (
                "com/facebook/mobileconfig/MobileConfigConstants$ADMINID.class",
                [2, 5, 8],
            ),
            (
                "com/facebook/mobileconfig/MobileConfigConstants$AD_ACCOUNT_ID.class",
                [2, 5, 8],
            ),
            (
                "com/facebook/mobileconfig/MobileConfigConstants$FAMILY_DEVICE_ID.class",
                [2, 5, 8],
            ),
            (
                "com/facebook/mobileconfig/MobileConfigConstants$FRLID.class",
                [2, 5, 8],
            ),
            (
                "com/facebook/mobileconfig/MobileConfigConstants$GROUP.class",
                [2, 5, 8],
            ),
            (
                "com/facebook/mobileconfig/MobileConfigConstants$PAGEID.class",
                [2, 5, 8],
            ),
            (
                "com/facebook/mobileconfig/MobileConfigConstants$SESSIONBASED.class",
                [2, 5, 8],
            ),
            (
                "com/facebook/mobileconfig/MobileConfigConstants$SESSIONLESS.class",
                [2, 5, 8],
            ),
            (
                "com/facebook/mobileconfig/MobileConfigConstants$WEARABLE_DEVICE_OWNER_ID.class",
                [2, 5, 8],
            ),
            (
                "com/facebook/mobileconfig/MobileConfigDefaults.class",
                [21, 0, 9],
            ),
            (
                "com/facebook/mobileconfig/MobileConfigLegacyLocalConfigIds.class",
                [2, 6742, 4],
            ),
            (
                "com/facebook/mobileconfig/MobileConfigParamNames.class",
                [40, 1, 15],
            ),
            (
                "com/facebook/mobileconfig/MobileConfigParamNames0.class",
                [7, 0, 7],
            ),
            (
                "com/facebook/mobileconfig/MobileConfigParamNames1.class",
                [7, 0, 7],
            ),
            (
                "com/facebook/mobileconfig/MobileConfigParamNames2.class",
                [7, 0, 7],
            ),
            (
                "com/facebook/mobileconfig/MobileConfigParamNames3.class",
                [7, 0, 7],
            ),
            (
                "com/facebook/mobileconfig/MobileConfigParamNames4.class",
                [7, 0, 7],
            ),
            (
                "com/facebook/mobileconfig/MobileConfigParamNames5.class",
                [7, 0, 7],
            ),
            (
                "com/facebook/mobileconfig/MobileConfigParamNames6.class",
                [7, 0, 7],
            ),
            (
                "com/facebook/mobileconfig/MobileConfigParamNames7.class",
                [7, 0, 7],
            ),
            (
                "com/facebook/mobileconfig/MobileConfigParams0.class",
                [2, 16566, 4],
            ),
            (
                "com/facebook/mobileconfig/MobileConfigParams1.class",
                [2, 16405, 4],
            ),
            (
                "com/facebook/mobileconfig/MobileConfigParams2.class",
                [2, 16184, 4],
            ),
            (
                "com/facebook/mobileconfig/MobileConfigParams3.class",
                [2, 16405, 4],
            ),
        ];
        let mut classes: Vec<Cow<'_, str>> = raw_rows
            .iter()
            .map(|(name, _)| Cow::Borrowed(*name))
            .collect();
        classes.sort_by(|a, b| {
            a.strip_suffix(".class")
                .unwrap_or(a)
                .cmp(b.strip_suffix(".class").unwrap_or(b))
        });

        let class_ref_counts: FxHashMap<Cow<'_, str>, [i64; 3]> = raw_rows
            .iter()
            .map(|(name, counts)| (Cow::Borrowed(*name), *counts))
            .collect();

        let mut filter = FxHashMap::default();
        filter.insert(
            Cow::Borrowed("mc"),
            FilterDexInfo {
                dex_units: None,
                primary_dex_class_names: vec![],
                secondary_dex_class_names: classes.clone(),
                weight_estimate: Cow::Borrowed("8232224"),
                method_ref_count: Cow::Borrowed("124"),
                field_ref_count: Cow::Borrowed("72367"),
                type_ref_count: Cow::Borrowed("53"),
                class_ref_counts: class_ref_counts.clone(),
            },
        );
        let mut meta = IndexMap::new();
        meta.insert(Cow::Borrowed("mc"), Cow::Borrowed("//apps:mc"));
        let t2m = FxHashMap::default();

        let sorted = sort_pre_dexed_files(
            filter,
            &meta,
            &t2m,
            5_242_880,
            false,
            DEFAULT_STABLE_SECONDARY_BUCKETS,
        )
        .expect("mobileconfig fixture sort failed");
        let groups: Vec<Vec<String>> = sorted[ROOT_MODULE]
            .secondary
            .groups
            .iter()
            .map(|g| {
                g.iter()
                    .flat_map(|e| e.class_names.iter().map(|c| c.to_string()))
                    .collect()
            })
            .collect();

        assert_eq!(groups.len(), 3, "expected 3 reviewed groups from fixture");
        assert_eq!(groups[0].len(), 17);
        assert_eq!(groups[1].len(), 10);
        assert_eq!(
            groups[2],
            vec!["com/facebook/mobileconfig/MobileConfigParams3.class"]
        );

        let group_ref_totals: Vec<[i64; 3]> = groups
            .iter()
            .map(|g| {
                g.iter().fold([0i64; 3], |acc, name| {
                    let c = class_ref_counts[name.as_str()];
                    [acc[0] + c[0], acc[1] + c[1], acc[2] + c[2]]
                })
            })
            .collect();
        assert_eq!(
            group_ref_totals,
            vec![[135, 6807, 148], [55, 49155, 61], [2, 16405, 4]],
            "per-group ref counts must match mobileconfig_definition_lib_ref_count.json"
        );
    }

    #[test]
    fn test_stable_buckets_isolate_single_library_edit() {
        let num_libs = 1024usize;
        let ids: Vec<String> = (0..num_libs).map(|i| format!("lib_{i}")).collect();
        let targets: Vec<String> = (0..num_libs)
            .map(|i| format!("//app/pkg_{i}:lib_{i}"))
            .collect();
        let classes: Vec<String> = (0..num_libs)
            .map(|i| format!("com/pkg/C{i}.class"))
            .collect();
        let extra_class = "com/pkg/CExtra.class".to_owned();

        let make_run = |edit_idx: Option<usize>, buckets: usize| -> Vec<Vec<String>> {
            let mut filter = FxHashMap::default();
            let mut meta = IndexMap::new();
            for i in 0..num_libs {
                let w = 180 + ((i as i64 * 73) % 140);
                let mut units = vec![unit(w, 10, 10, 10, false, &[classes[i].as_str()])];
                if edit_idx == Some(i) {
                    units.push(unit(50, 10, 10, 10, false, &[extra_class.as_str()]));
                }
                filter.insert(
                    Cow::Borrowed(ids[i].as_str()),
                    FilterDexInfo {
                        dex_units: Some(units),
                        primary_dex_class_names: vec![],
                        secondary_dex_class_names: vec![],
                        weight_estimate: Cow::Borrowed(""),
                        method_ref_count: Cow::Borrowed(""),
                        field_ref_count: Cow::Borrowed(""),
                        type_ref_count: Cow::Borrowed(""),
                        class_ref_counts: FxHashMap::default(),
                    },
                );
                meta.insert(
                    Cow::Borrowed(ids[i].as_str()),
                    Cow::Borrowed(targets[i].as_str()),
                );
            }
            let t2m = FxHashMap::default();
            let sorted = sort_pre_dexed_files(filter, &meta, &t2m, 1000, false, buckets)
                .expect("sort failed");
            sorted[ROOT_MODULE]
                .secondary
                .groups
                .iter()
                .map(|g| {
                    g.iter()
                        .flat_map(|e| e.class_names.iter().map(|c| c.to_string()))
                        .collect()
                })
                .collect()
        };

        let seq_base = make_run(None, 1);
        let stab_base = make_run(None, 16);

        // Every original class must appear in exactly one group.
        let mut all_classes: Vec<String> = stab_base.iter().flatten().cloned().collect();
        all_classes.sort();
        let mut expected = classes.clone();
        expected.sort();
        assert_eq!(all_classes, expected);

        let diff_count = |a: &[Vec<String>], b: &[Vec<String>]| -> usize {
            a.iter().zip(b.iter()).filter(|(x, y)| x != y).count() + a.len().abs_diff(b.len())
        };

        let mut seq_total = 0usize;
        let mut stab_total = 0usize;
        for edit_idx in [10, 50, 100, 150, 200, 250, 300, 350] {
            seq_total += diff_count(&seq_base, &make_run(Some(edit_idx), 1));
            stab_total += diff_count(&stab_base, &make_run(Some(edit_idx), 16));
        }

        assert!(
            stab_total * 5 < seq_total,
            "expected bucketed packing to cut invalidated shards >5x (seq_total={seq_total}, stab_total={stab_total})"
        );
    }

    #[test]
    fn test_stable_buckets_threshold_counts_root_module_only() {
        let voltron_libs = 300usize;
        let root_libs = 20usize;
        let total = voltron_libs + root_libs;
        let ids: Vec<String> = (0..total).map(|i| format!("lib_{i}")).collect();
        let targets: Vec<String> = (0..total).map(|i| format!("//app:lib_{i}")).collect();
        let classes: Vec<String> = (0..total).map(|i| format!("com/pkg/C{i}.class")).collect();

        let mut filter = FxHashMap::default();
        let mut meta = IndexMap::new();
        let mut t2m = FxHashMap::default();
        for i in 0..total {
            filter.insert(
                Cow::Borrowed(ids[i].as_str()),
                FilterDexInfo {
                    dex_units: Some(vec![unit(10, 5, 5, 5, false, &[classes[i].as_str()])]),
                    primary_dex_class_names: vec![],
                    secondary_dex_class_names: vec![],
                    weight_estimate: Cow::Borrowed(""),
                    method_ref_count: Cow::Borrowed(""),
                    field_ref_count: Cow::Borrowed(""),
                    type_ref_count: Cow::Borrowed(""),
                    class_ref_counts: FxHashMap::default(),
                },
            );
            meta.insert(
                Cow::Borrowed(ids[i].as_str()),
                Cow::Borrowed(targets[i].as_str()),
            );
            if i < voltron_libs {
                t2m.insert(targets[i].clone(), "voltron_mod".to_owned());
            }
        }

        let sorted = sort_pre_dexed_files(
            filter,
            &meta,
            &t2m,
            10000,
            false,
            DEFAULT_STABLE_SECONDARY_BUCKETS,
        )
        .expect("sort failed");
        // Only 20 tiny root libs (< 256 threshold): must pack into 1 root secondary dex,
        // not fragment across ~20 buckets.
        assert_eq!(sorted[ROOT_MODULE].secondary.groups.len(), 1);
    }

    #[test]
    fn test_stable_buckets_skipped_for_many_small_root_libs() {
        // 300 small root libs that sequentially fit in 4 secondary dexes (75 libs/dex).
        // Default 64-way bucketing must stay disabled so mid-size apps do not fragment
        // into ~60 underfilled dexes.
        let num_libs = 300usize;
        let ids: Vec<String> = (0..num_libs).map(|i| format!("lib_{i}")).collect();
        let targets: Vec<String> = (0..num_libs).map(|i| format!("//app:lib_{i}")).collect();
        let classes: Vec<String> = (0..num_libs)
            .map(|i| format!("com/pkg/C{i}.class"))
            .collect();

        let mut filter = FxHashMap::default();
        let mut meta = IndexMap::new();
        for i in 0..num_libs {
            filter.insert(
                Cow::Borrowed(ids[i].as_str()),
                FilterDexInfo {
                    dex_units: Some(vec![unit(10, 5, 5, 5, false, &[classes[i].as_str()])]),
                    primary_dex_class_names: vec![],
                    secondary_dex_class_names: vec![],
                    weight_estimate: Cow::Borrowed(""),
                    method_ref_count: Cow::Borrowed(""),
                    field_ref_count: Cow::Borrowed(""),
                    type_ref_count: Cow::Borrowed(""),
                    class_ref_counts: FxHashMap::default(),
                },
            );
            meta.insert(
                Cow::Borrowed(ids[i].as_str()),
                Cow::Borrowed(targets[i].as_str()),
            );
        }

        let t2m = FxHashMap::default();
        let sorted = sort_pre_dexed_files(
            filter,
            &meta,
            &t2m,
            750,
            false,
            DEFAULT_STABLE_SECONDARY_BUCKETS,
        )
        .expect("sort failed");
        assert_eq!(sorted[ROOT_MODULE].secondary.groups.len(), 4);
    }
}

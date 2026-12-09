/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

//! The dependencies of a computation: the log that records them while the computation runs,
//! and the form in which a certificate stores them.

use crate::core::graph::revision::Revision;
use crate::deps::graph::DepEdge;
use crate::deps::graph::SeriesParallelDeps;
#[cfg(test)]
use crate::key::DiceKey;
use crate::value::DiceValidity;

pub(crate) mod encoding;
pub(crate) mod graph;
pub(crate) mod iterator;
pub(crate) mod log;

/// The dependencies of a computation in series-parallel form, and whether any of them had a
/// transient value. Built from the computation's [`log::DepLog`] when the computation has
/// finished.
pub(crate) struct RecordedDeps {
    pub(crate) deps: SeriesParallelDeps<Option<Revision>>,
    pub(crate) deps_validity: DiceValidity,
}

impl RecordedDeps {
    pub(crate) fn new() -> Self {
        RecordedDeps {
            deps: SeriesParallelDeps::None,
            deps_validity: DiceValidity::Valid,
        }
    }

    /// Adds a dependency, in series after everything added so far.
    fn record(&mut self, edge: DepEdge<Option<Revision>>, validity: DiceValidity) {
        self.deps.insert(edge);
        self.deps_validity.and(validity);
    }

    #[cfg(test)]
    fn record_fresh_valid_key(&mut self, index: u32) {
        self.record(DepEdge::new(DiceKey { index }, None), DiceValidity::Valid);
    }

    /// Adds the dependencies of the branches of a parallel compute, in series after everything
    /// added so far.
    fn insert_parallel(&mut self, parallel: Vec<RecordedDeps>) {
        let mut new_keys = 0;
        let mut new_specs = 0;

        for dep in &parallel {
            self.deps_validity.and(dep.deps_validity);
            let header = dep.deps.header();
            new_keys += header.keys_len();
            new_specs += header.encoded_len();
        }
        if new_keys == 0 {
            return;
        }

        self.deps
            .insert_parallel(parallel.into_iter().map(|v| v.deps), new_keys, new_specs);
    }
}

#[cfg(test)]
mod tests {

    use itertools::Itertools;

    use crate::core::graph::revision::Revision;
    use crate::deps::RecordedDeps;
    use crate::deps::iterator::ParallelNodeIterator;
    use crate::deps::iterator::SeriesParallelDepsIteratorItem;

    struct DisplaySPDeps<'a, T: Iterator<Item = SeriesParallelDepsIteratorItem<'a, Option<Revision>>>>(
        T,
    );
    impl<'a, T: Iterator<Item = SeriesParallelDepsIteratorItem<'a, Option<Revision>>>>
        DisplaySPDeps<'a, T>
    {
        fn debug_string(self) -> String {
            SeriesNodeDisplay(self.0)
                .as_lines()
                .into_iter()
                .map(|v| v.trim().to_owned())
                .join("\n")
        }
    }

    struct SeriesNodeDisplay<
        'a,
        T: Iterator<Item = SeriesParallelDepsIteratorItem<'a, Option<Revision>>>,
    >(T);
    impl<'a, T: Iterator<Item = SeriesParallelDepsIteratorItem<'a, Option<Revision>>>>
        SeriesNodeDisplay<'a, T>
    {
        fn as_lines(&mut self) -> Vec<String> {
            let mut lines = Vec::new();
            lines.push("S".to_owned());
            for item in self.0.by_ref() {
                lines.push("|".to_owned());
                match item {
                    SeriesParallelDepsIteratorItem::Key(edge) => {
                        lines.push(format!("K({})", edge.key.index))
                    }
                    SeriesParallelDepsIteratorItem::Parallel(p) => {
                        lines.extend(ParallelNodeDisplay(p).as_lines())
                    }
                }
            }
            lines.push("|".to_owned());
            lines.push("E".to_owned());
            lines
        }
    }

    struct ParallelNodeDisplay<'a>(ParallelNodeIterator<'a, Option<Revision>>);
    impl ParallelNodeDisplay<'_> {
        fn as_lines(&mut self) -> Vec<String> {
            let mut inner_lines = Vec::new();
            let mut inner_widths = Vec::new();
            let mut longest = 0;
            for item in self.0.by_ref() {
                let lines = SeriesNodeDisplay(item).as_lines();
                let width = lines.iter().map(|v| v.len()).max().unwrap_or(1);
                longest = std::cmp::max(longest, lines.len());
                inner_lines.push(lines);
                inner_widths.push(width);
            }

            let mut lines = Vec::new();
            lines.push("P".to_owned());

            let mut prefix_line = String::new();
            let mut suffix_line = String::new();
            let mut total_width = 0;
            for (i, width) in inner_widths.iter().enumerate() {
                total_width += width + 1;
                if i == 0 {
                    prefix_line += "|";
                    suffix_line += "|";
                } else {
                    prefix_line += "\\";
                    suffix_line += "/";
                }
                // 1 short because we want to offset the \ and /
                prefix_line += &" ".repeat(total_width - prefix_line.len() - 1);
                suffix_line += &" ".repeat(total_width - suffix_line.len() - 1);
            }

            lines.push(prefix_line);
            for i in 0..longest {
                let mut line = String::new();
                let mut total_width = 0;
                for j in 0..inner_lines.len() {
                    total_width += inner_widths[j] + 1;
                    match inner_lines[j].get(i) {
                        Some(v) => line += v,
                        None => line += "|",
                    }
                    line += &" ".repeat(total_width - line.len());
                }
                lines.push(line);
            }
            lines.push(suffix_line);
            lines.push("J".to_owned());
            lines
        }
    }

    #[test]
    fn test_series_parallel_record_and_iter() -> anyhow::Result<()> {
        let mut tracker = RecordedDeps::new();

        {
            let mut s1 = RecordedDeps::new();
            for i in 11..=19 {
                s1.record_fresh_valid_key(i);
            }

            let mut s2 = RecordedDeps::new();
            s2.record_fresh_valid_key(21);
            {
                let mut s3a = RecordedDeps::new();
                s3a.record_fresh_valid_key(22);
                s3a.record_fresh_valid_key(23);

                let mut s3b = RecordedDeps::new();
                s3b.record_fresh_valid_key(24);
                s3b.record_fresh_valid_key(25);

                s2.insert_parallel(vec![s3a, s3b]);
            }

            tracker.insert_parallel(vec![s1, s2]);
        }

        tracker.record_fresh_valid_key(91);
        tracker.record_fresh_valid_key(92);
        tracker.record_fresh_valid_key(93);

        {
            let mut branches = Vec::new();
            for i in 0..5 {
                let mut s = RecordedDeps::new();
                s.record_fresh_valid_key(32 + i);
                branches.push(s);
            }
            tracker.insert_parallel(branches);
        }
        tracker.record_fresh_valid_key(94);
        tracker.record_fresh_valid_key(95);

        let deps = tracker;

        eprintln!("{:?}", deps.deps);

        let rendered = DisplaySPDeps(deps.deps.iter()).debug_string();

        let expected = indoc::indoc! {r"
                S
                |
                P
                |    \
                S     S
                |     |
                K(11) K(21)
                |     |
                K(12) P
                |     |    \
                K(13) S     S
                |     |     |
                K(14) K(22) K(24)
                |     |     |
                K(15) K(23) K(25)
                |     |     |
                K(16) E     E
                |     |    /
                K(17) J
                |     |
                K(18) E
                |     |
                K(19) |
                |     |
                E     |
                |    /
                J
                |
                K(91)
                |
                K(92)
                |
                K(93)
                |
                P
                |    \     \     \     \
                S     S     S     S     S
                |     |     |     |     |
                K(32) K(33) K(34) K(35) K(36)
                |     |     |     |     |
                E     E     E     E     E
                |    /     /     /     /
                J
                |
                K(94)
                |
                K(95)
                |
                E
        "}
        .trim();
        assert_eq!(
            rendered, expected,
            "rendered:\n{}\nexpected:\n{}\n\n{:?}",
            rendered, expected, deps.deps
        );

        Ok(())
    }
}

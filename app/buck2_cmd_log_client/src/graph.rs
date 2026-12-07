/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

use std::collections::BTreeSet;
use std::io::Write;

use buck2_client_ctx::client_ctx::BuckSubcommand;
use buck2_client_ctx::client_ctx::ClientCommandContext;
use buck2_client_ctx::common::BuckArgMatches;
use buck2_client_ctx::event_log_options::EventLogOptions;
use buck2_client_ctx::events_ctx::EventsCtx;
use buck2_client_ctx::exit_result::ExitResult;
use buck2_data::action_graph_alias::Canonical;
use buck2_error::conversion::from_any_with_tag;
use buck2_event_log::stream_value::StreamValue;
use buck2_hash::BuckMutMap;
use buck2_hash::BuckMutSet;
use serde::Serialize;
use tokio_stream::StreamExt;

/// Print the action graph recorded in a build's event log, as JSON Lines.
///
/// Record the graph by building with `--setting event_log.action_graph=true`. Each line is a
/// record with a `kind`: a `header` first, then the actions that ran, the transitive sets and
/// reused actions they refer to, and `stats` last. `stats.complete` is false when the graph can't
/// be trusted as complete, and `stats.integrity` says why.
///
/// The records and their fields:
/// https://buck2.build/docs/users/build_observability/action_graph/
#[derive(Debug, clap::Parser)]
pub struct GraphCommand {
    #[clap(flatten)]
    event_log: EventLogOptions,
}

impl BuckSubcommand for GraphCommand {
    const COMMAND_NAME: &'static str = "log-graph";

    async fn exec_impl(
        self,
        _matches: BuckArgMatches<'_>,
        ctx: ClientCommandContext<'_>,
        _events_ctx: &mut EventsCtx,
    ) -> ExitResult {
        let log_path = self.event_log.get(&ctx).await?;
        let (invocation, mut events) = log_path.unpack_stream().await?;
        let command = invocation.display_command_line();

        buck2_client_ctx::stdio::print_with_writer::<buck2_error::Error, _>(async |w| {
            let mut w = std::io::BufWriter::new(w);
            let mut reader = GraphReader::default();
            reader.write(&mut w, &Record::Header { command: &command })?;
            while let Some(event) = events.try_next().await? {
                if let StreamValue::Event(event) = event {
                    reader.event(&mut w, &event)?;
                }
            }
            reader.finish(&mut w)?;
            w.flush()?;
            Ok(())
        })
        .await?;
        ExitResult::success()
    }
}

/// Why a recorded graph can't be trusted as complete. When you change these, update their list in
/// `docs/users/build_observability/action_graph.md`.
#[derive(Debug, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Integrity {
    NoFooter,
    Incomplete {
        reason: String,
    },
    EventCountMismatch {
        events: &'static str,
        footer: u64,
        stream: u64,
    },
    DanglingReferences {
        count: u64,
    },
    ConcurrentCommands {
        trace_ids: Vec<String>,
    },
}

/// One line of output. When you change a record or its fields, update
/// `docs/users/build_observability/action_graph.md`, which documents them for users.
#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Record<'a> {
    Header {
        command: &'a str,
    },
    Action {
        span: u64,
        key: Option<&'a buck2_data::ActionKey>,
        category: &'a str,
        identifier: &'a str,
        deps: &'a [u64],
        reused: &'a [u64],
        tsets: &'a [u64],
    },
    LambdaInputs {
        span: u64,
        deps: &'a [u64],
        reused: &'a [u64],
        tsets: &'a [u64],
    },
    Tset {
        id: u64,
        display_key: &'a str,
        own: &'a [u64],
        reused: &'a [u64],
        children: &'a [u64],
        contents_omitted: bool,
    },
    Dangling {
        span: u64,
        referenced_by: u64,
    },
    Structure {
        id: u64,
        key: Option<&'a buck2_data::ActionKey>,
        category: &'a str,
        identifier: &'a str,
        deps: &'a [u64],
        reused: &'a [u64],
        tsets: &'a [u64],
        inputs_omitted: bool,
    },
    Alias {
        id: u64,
        key: Option<&'a buck2_data::ActionKey>,
        canonical_span: Option<u64>,
        canonical_id: Option<u64>,
    },
    DanglingTset {
        id: u64,
    },
    DanglingReused {
        id: u64,
    },
    Stats {
        actions: u64,
        edges: u64,
        reused: u64,
        lambda_inputs: u64,
        tsets: u64,
        tsets_contents_omitted: u64,
        tset_def_events: u64,
        structures: u64,
        structures_inputs_omitted: u64,
        aliases: u64,
        dangling: u64,
        dangling_tsets: u64,
        dangling_reused: u64,
        schema: Option<u32>,
        footer: Option<&'a buck2_data::ActionGraphFooter>,
        integrity: &'a [Integrity],
        complete: bool,
    },
}

/// A transitive-set definition, merged across the events it was split into.
#[derive(Default)]
struct TsetDef {
    display_key: String,
    own: Vec<u64>,
    reused: Vec<u64>,
    children: Vec<u64>,
    contents_omitted: bool,
}

#[derive(Default)]
struct GraphReader {
    actions: u64,
    edges: u64,
    reused: u64,
    tsets: BuckMutMap<u64, TsetDef>,
    tset_def_events: u64,
    structures: Vec<buck2_data::ActionGraphStructureDef>,
    aliases: Vec<buck2_data::ActionGraphAlias>,
    lambda_inputs: Vec<buck2_data::ActionGraphLambdaInputs>,
    /// Set ids referred to by actions.
    referenced_tsets: BuckMutSet<u64>,
    /// Reused-action ids referred to.
    referenced_reused: BuckMutSet<u64>,
    /// Spans of the actions seen so far.
    defined: BuckMutSet<u64>,
    /// Spans referred to before any action with that span was seen, with one referrer each.
    undefined: BuckMutMap<u64, u64>,
    schema: Option<u32>,
    footer: Option<buck2_data::ActionGraphFooter>,
    /// Trace ids of other commands that shared the daemon while this one ran.
    concurrent_commands: BTreeSet<String>,
}

impl GraphReader {
    fn write(&self, w: &mut impl Write, record: &Record<'_>) -> buck2_error::Result<()> {
        serde_json::to_writer(&mut *w, record)
            .map_err(|e| from_any_with_tag(e, buck2_error::ErrorTag::Tier0))?;
        w.write_all(b"\n")?;
        Ok(())
    }

    fn event(
        &mut self,
        w: &mut impl Write,
        event: &buck2_data::BuckEvent,
    ) -> buck2_error::Result<()> {
        match &event.data {
            Some(buck2_data::buck_event::Data::SpanEnd(end)) => {
                if let Some(buck2_data::span_end_event::Data::ActionExecution(action)) = &end.data {
                    self.action(w, event.span_id, action)?;
                }
            }
            Some(buck2_data::buck_event::Data::Instant(instant)) => match &instant.data {
                Some(buck2_data::instant_event::Data::ActionGraphStart(start)) => {
                    self.schema = Some(start.schema);
                }
                Some(buck2_data::instant_event::Data::ActionGraphFooter(footer)) => {
                    self.footer = Some(*footer);
                }
                Some(buck2_data::instant_event::Data::ActionGraphStructureDef(def)) => {
                    self.structures.push(def.clone());
                }
                Some(buck2_data::instant_event::Data::ActionGraphAlias(alias)) => {
                    self.aliases.push(alias.clone());
                }
                Some(buck2_data::instant_event::Data::ActionGraphLambdaInputs(inputs)) => {
                    self.lambda_inputs.push(inputs.clone());
                }
                Some(buck2_data::instant_event::Data::ConcurrentCommands(concurrent)) => {
                    self.concurrent_commands
                        .extend(concurrent.trace_ids.iter().cloned());
                }
                Some(buck2_data::instant_event::Data::TransitiveSetProjectionDef(def)) => {
                    self.tset_def_events += 1;
                    let tset = self.tsets.entry(def.tset_id).or_default();
                    if tset.display_key.is_empty() {
                        tset.display_key.clone_from(&def.display_key);
                    }
                    tset.contents_omitted |= def.contents_omitted;
                    let (own, reused, children) = producers(def.producers.as_ref());
                    tset.own.extend(own);
                    tset.reused.extend(reused);
                    tset.children.extend(children);
                }
                _ => {}
            },
            _ => {}
        }
        Ok(())
    }

    fn action(
        &mut self,
        w: &mut impl Write,
        span: u64,
        action: &buck2_data::ActionExecutionEnd,
    ) -> buck2_error::Result<()> {
        // A recording command writes the start event before any action ends.
        if self.schema.is_none() {
            return Err(not_recorded());
        }
        let (deps, reused, tsets) = producers(action.graph_producers.as_ref());
        self.actions += 1;
        self.edges += deps.len() as u64;
        self.reused += reused.len() as u64;
        self.referenced_tsets.extend(tsets);
        self.referenced_reused.extend(reused);
        for dep in deps {
            if !self.defined.contains(dep) {
                self.undefined.entry(*dep).or_insert(span);
            }
        }
        self.defined.insert(span);
        self.undefined.remove(&span);

        let name = action.name.as_ref();
        self.write(
            w,
            &Record::Action {
                span,
                key: action.key.as_ref(),
                category: name.map_or("", |n| n.category.as_str()),
                identifier: name.map_or("", |n| n.identifier.as_str()),
                deps,
                reused,
                tsets,
            },
        )
    }

    fn finish(mut self, w: &mut impl Write) -> buck2_error::Result<()> {
        if self.schema.is_none() {
            return Err(not_recorded());
        }
        let mut ids: Vec<u64> = self.tsets.keys().copied().collect();
        ids.sort_unstable();
        let mut referenced_tsets = std::mem::take(&mut self.referenced_tsets);
        for id in &ids {
            let tset = &self.tsets[id];
            for span in &tset.own {
                if !self.defined.contains(span) {
                    self.undefined.entry(*span).or_insert(0);
                }
            }
            referenced_tsets.extend(&tset.children);
            self.referenced_reused.extend(&tset.reused);
            self.write(
                w,
                &Record::Tset {
                    id: *id,
                    display_key: &tset.display_key,
                    own: &tset.own,
                    reused: &tset.reused,
                    children: &tset.children,
                    contents_omitted: tset.contents_omitted,
                },
            )?;
        }

        let mut defined_reused = BuckMutSet::default();
        for structure in &self.structures {
            let (deps, reused, tsets) = producers(structure.producers.as_ref());
            for span in deps {
                if !self.defined.contains(span) {
                    self.undefined.entry(*span).or_insert(0);
                }
            }
            referenced_tsets.extend(tsets);
            self.referenced_reused.extend(reused);
            defined_reused.insert(structure.reused_id);
            let name = structure.name.as_ref();
            self.write(
                w,
                &Record::Structure {
                    id: structure.reused_id,
                    key: structure.key.as_ref(),
                    category: name.map_or("", |n| n.category.as_str()),
                    identifier: name.map_or("", |n| n.identifier.as_str()),
                    deps,
                    reused,
                    tsets,
                    inputs_omitted: structure.inputs_omitted,
                },
            )?;
        }

        for alias in &self.aliases {
            defined_reused.insert(alias.id);
            let (canonical_span, canonical_id) = match alias.canonical {
                Some(Canonical::SpanId(span)) => {
                    if !self.defined.contains(&span) {
                        self.undefined.entry(span).or_insert(0);
                    }
                    (Some(span), None)
                }
                Some(Canonical::ReusedId(id)) => {
                    self.referenced_reused.insert(id);
                    (None, Some(id))
                }
                None => (None, None),
            };
            self.write(
                w,
                &Record::Alias {
                    id: alias.id,
                    key: alias.key.as_ref(),
                    canonical_span,
                    canonical_id,
                },
            )?;
        }

        for inputs in &self.lambda_inputs {
            let (deps, reused, tsets) = producers(inputs.producers.as_ref());
            for span in std::iter::once(&inputs.span_id).chain(deps) {
                if !self.defined.contains(span) {
                    self.undefined.entry(*span).or_insert(0);
                }
            }
            self.edges += deps.len() as u64;
            self.reused += reused.len() as u64;
            referenced_tsets.extend(tsets);
            self.referenced_reused.extend(reused);
            self.write(
                w,
                &Record::LambdaInputs {
                    span: inputs.span_id,
                    deps,
                    reused,
                    tsets,
                },
            )?;
        }

        let mut dangling: Vec<_> = self.undefined.iter().map(|(s, r)| (*s, *r)).collect();
        dangling.sort_unstable();
        for (span, referenced_by) in &dangling {
            self.write(
                w,
                &Record::Dangling {
                    span: *span,
                    referenced_by: *referenced_by,
                },
            )?;
        }
        let mut dangling_tsets: Vec<u64> = referenced_tsets
            .into_iter()
            .filter(|id| !self.tsets.contains_key(id))
            .collect();
        dangling_tsets.sort_unstable();
        for id in &dangling_tsets {
            self.write(w, &Record::DanglingTset { id: *id })?;
        }
        let mut dangling_reused: Vec<u64> = self
            .referenced_reused
            .iter()
            .copied()
            .filter(|id| !defined_reused.contains(id))
            .collect();
        dangling_reused.sort_unstable();
        for id in &dangling_reused {
            self.write(w, &Record::DanglingReused { id: *id })?;
        }
        let dangling_count = (dangling.len() + dangling_tsets.len() + dangling_reused.len()) as u64;
        let integrity = self.integrity(dangling_count);
        self.write(
            w,
            &Record::Stats {
                actions: self.actions,
                edges: self.edges,
                reused: self.reused,
                lambda_inputs: self.lambda_inputs.len() as u64,
                tsets: ids.len() as u64,
                tsets_contents_omitted: self.tsets.values().filter(|t| t.contents_omitted).count()
                    as u64,
                tset_def_events: self.tset_def_events,
                structures: self.structures.len() as u64,
                structures_inputs_omitted: self
                    .structures
                    .iter()
                    .filter(|s| s.inputs_omitted)
                    .count() as u64,
                aliases: self.aliases.len() as u64,
                dangling: dangling.len() as u64,
                dangling_tsets: dangling_tsets.len() as u64,
                dangling_reused: dangling_reused.len() as u64,
                schema: self.schema,
                footer: self.footer.as_ref(),
                integrity: &integrity,
                complete: integrity.is_empty(),
            },
        )
    }

    fn integrity(&self, dangling_count: u64) -> Vec<Integrity> {
        let mut integrity = Vec::new();
        match &self.footer {
            None => integrity.push(Integrity::NoFooter),
            Some(footer) => {
                if let Some(reason) = footer.incomplete {
                    integrity.push(Integrity::Incomplete {
                        reason: buck2_data::action_graph_footer::Incomplete::try_from(reason)
                            .map_or_else(
                                |_| reason.to_string(),
                                |r| r.as_str_name().to_lowercase(),
                            ),
                    });
                } else {
                    // Kind by kind: a total would hide an event lost of one kind behind an
                    // extra one of another.
                    let counts = [
                        ("action_ends", footer.action_ends, self.actions),
                        (
                            "tset_def_events",
                            footer.tset_def_events,
                            self.tset_def_events,
                        ),
                        (
                            "structure_defs",
                            footer.structure_defs,
                            self.structures.len() as u64,
                        ),
                        ("aliases", footer.aliases, self.aliases.len() as u64),
                        (
                            "lambda_inputs",
                            footer.lambda_inputs,
                            self.lambda_inputs.len() as u64,
                        ),
                    ];
                    integrity.extend(counts.into_iter().filter_map(|(events, footer, stream)| {
                        (footer != stream).then_some(Integrity::EventCountMismatch {
                            events,
                            footer,
                            stream,
                        })
                    }));
                }
            }
        }
        if dangling_count > 0 {
            integrity.push(Integrity::DanglingReferences {
                count: dangling_count,
            });
        }
        if !self.concurrent_commands.is_empty() {
            integrity.push(Integrity::ConcurrentCommands {
                trace_ids: self.concurrent_commands.iter().cloned().collect(),
            });
        }
        integrity
    }
}

fn not_recorded() -> buck2_error::Error {
    buck2_error::buck2_error!(
        buck2_error::ErrorTag::Input,
        "The event log has no recorded action graph: build with \
         `--setting event_log.action_graph=true` to record one"
    )
}

/// The span ids, reused ids and set ids a producers message lists, all empty without one.
fn producers(p: Option<&buck2_data::ActionGraphProducers>) -> (&[u64], &[u64], &[u64]) {
    p.map_or((&[], &[], &[]), |p| {
        (&p.span_ids, &p.reused_ids, &p.tset_ids)
    })
}

#[cfg(test)]
mod tests {
    use buck2_data::action_graph_footer::Incomplete;
    use serde_json::json;

    use super::*;

    fn action_end(span: u64, deps: Vec<u64>) -> buck2_data::BuckEvent {
        buck2_data::BuckEvent {
            span_id: span,
            data: Some(buck2_data::buck_event::Data::SpanEnd(
                buck2_data::SpanEndEvent {
                    data: Some(buck2_data::span_end_event::Data::ActionExecution(Box::new(
                        buck2_data::ActionExecutionEnd {
                            graph_producers: Some(buck2_data::ActionGraphProducers {
                                span_ids: deps,
                                ..Default::default()
                            }),
                            ..Default::default()
                        },
                    ))),
                    ..Default::default()
                },
            )),
            ..Default::default()
        }
    }

    fn start() -> buck2_data::BuckEvent {
        buck2_data::BuckEvent {
            data: Some(buck2_data::buck_event::Data::Instant(
                buck2_data::InstantEvent {
                    data: Some(buck2_data::instant_event::Data::ActionGraphStart(
                        buck2_data::ActionGraphStart { schema: 1 },
                    )),
                },
            )),
            ..Default::default()
        }
    }

    /// Reads a recorded log: `events` after a start event.
    fn read(events: &[buck2_data::BuckEvent]) -> Vec<serde_json::Value> {
        let mut out = Vec::new();
        let mut reader = GraphReader::default();
        for event in std::iter::once(&start()).chain(events) {
            reader.event(&mut out, event).unwrap();
        }
        reader.finish(&mut out).unwrap();
        String::from_utf8(out)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }

    #[test]
    fn test_actions_and_stats() {
        let records = read(&[action_end(1, vec![]), action_end(2, vec![1])]);
        assert_eq!(records.len(), 3, "two actions, then stats");
        assert_eq!(records[1]["kind"], "action");
        assert_eq!(records[1]["span"], 2);
        assert_eq!(records[1]["deps"], serde_json::json!([1]));
        let stats = &records[2];
        assert_eq!(
            (stats["actions"].as_u64(), stats["edges"].as_u64()),
            (Some(2), Some(1))
        );
        assert_eq!(stats["dangling"], 0);
        assert!(stats["footer"].is_null(), "no footer in this log");
    }

    fn tset_def(id: u64, own: Vec<u64>, children: Vec<u64>) -> buck2_data::BuckEvent {
        buck2_data::BuckEvent {
            data: Some(buck2_data::buck_event::Data::Instant(
                buck2_data::InstantEvent {
                    data: Some(
                        buck2_data::TransitiveSetProjectionDef {
                            tset_id: id,
                            producers: Some(buck2_data::ActionGraphProducers {
                                span_ids: own,
                                tset_ids: children,
                                ..Default::default()
                            }),
                            ..Default::default()
                        }
                        .into(),
                    ),
                },
            )),
            ..Default::default()
        }
    }

    #[test]
    fn test_split_tset_definitions_are_merged() {
        let mut consumer = action_end(2, vec![1]);
        let Some(buck2_data::buck_event::Data::SpanEnd(end)) = &mut consumer.data else {
            unreachable!()
        };
        let Some(buck2_data::span_end_event::Data::ActionExecution(action)) = &mut end.data else {
            unreachable!()
        };
        action.graph_producers.as_mut().unwrap().tset_ids = vec![0, 5];
        let records = read(&[
            action_end(1, vec![]),
            consumer,
            tset_def(0, vec![1], vec![]),
            tset_def(0, vec![], vec![3]),
        ]);
        let tset = records.iter().find(|r| r["kind"] == "tset").unwrap();
        assert_eq!(tset["own"], serde_json::json!([1]));
        assert_eq!(
            tset["children"],
            serde_json::json!([3]),
            "both parts of the split definition"
        );
        let undefined: Vec<_> = records
            .iter()
            .filter(|r| r["kind"] == "dangling_tset")
            .map(|r| r["id"].as_u64().unwrap())
            .collect();
        assert_eq!(
            undefined,
            vec![3, 5],
            "a child and an action reference with no definition"
        );
        let stats = records.last().unwrap();
        assert_eq!(
            (stats["tsets"].as_u64(), stats["tset_def_events"].as_u64()),
            (Some(1), Some(2))
        );
    }

    fn instant(data: buck2_data::instant_event::Data) -> buck2_data::BuckEvent {
        buck2_data::BuckEvent {
            data: Some(buck2_data::buck_event::Data::Instant(
                buck2_data::InstantEvent { data: Some(data) },
            )),
            ..Default::default()
        }
    }

    #[test]
    fn test_omitted_definitions_resolve_references() {
        let mut consumer = action_end(1, vec![]);
        let Some(buck2_data::buck_event::Data::SpanEnd(end)) = &mut consumer.data else {
            unreachable!()
        };
        let Some(buck2_data::span_end_event::Data::ActionExecution(action)) = &mut end.data else {
            unreachable!()
        };
        let producers = action.graph_producers.as_mut().unwrap();
        producers.reused_ids = vec![7];
        producers.tset_ids = vec![0];
        let records = read(&[
            consumer,
            instant(
                buck2_data::ActionGraphStructureDef {
                    reused_id: 7,
                    inputs_omitted: true,
                    ..Default::default()
                }
                .into(),
            ),
            instant(
                buck2_data::TransitiveSetProjectionDef {
                    tset_id: 0,
                    contents_omitted: true,
                    ..Default::default()
                }
                .into(),
            ),
        ]);
        let structure = records.iter().find(|r| r["kind"] == "structure").unwrap();
        assert_eq!(structure["inputs_omitted"], true);
        let tset = records.iter().find(|r| r["kind"] == "tset").unwrap();
        assert_eq!(tset["contents_omitted"], true);
        let stats = records.last().unwrap();
        assert_eq!(
            (
                stats["structures_inputs_omitted"].as_u64(),
                stats["tsets_contents_omitted"].as_u64()
            ),
            (Some(1), Some(1))
        );
        assert_eq!(
            (
                stats["dangling_reused"].as_u64(),
                stats["dangling_tsets"].as_u64()
            ),
            (Some(0), Some(0)),
            "a definition without inputs still defines what it names"
        );
    }

    #[test]
    fn test_aliases_define_reused_ids() {
        let mut consumer = action_end(1, vec![]);
        let Some(buck2_data::buck_event::Data::SpanEnd(end)) = &mut consumer.data else {
            unreachable!()
        };
        let Some(buck2_data::span_end_event::Data::ActionExecution(action)) = &mut end.data else {
            unreachable!()
        };
        action.graph_producers.as_mut().unwrap().reused_ids = vec![0, 1];
        let records = read(&[
            consumer,
            instant(
                buck2_data::ActionGraphAlias {
                    id: 0,
                    canonical: Some(Canonical::ReusedId(2)),
                    ..Default::default()
                }
                .into(),
            ),
            instant(
                buck2_data::ActionGraphStructureDef {
                    reused_id: 2,
                    inputs_omitted: true,
                    ..Default::default()
                }
                .into(),
            ),
        ]);
        let alias = records.iter().find(|r| r["kind"] == "alias").unwrap();
        assert_eq!(
            (alias["id"].as_u64(), alias["canonical_id"].as_u64()),
            (Some(0), Some(2))
        );
        let dangling: Vec<_> = records
            .iter()
            .filter(|r| r["kind"] == "dangling_reused")
            .map(|r| r["id"].as_u64().unwrap())
            .collect();
        assert_eq!(
            dangling,
            vec![1],
            "the alias and the structure define 0 and 2"
        );
    }

    #[test]
    fn test_lambda_inputs() {
        let lambda_inputs = |span_id, deps| {
            instant(
                buck2_data::ActionGraphLambdaInputs {
                    span_id,
                    producers: Some(buck2_data::ActionGraphProducers {
                        span_ids: deps,
                        ..Default::default()
                    }),
                }
                .into(),
            )
        };
        let records = read(&[
            action_end(1, vec![]),
            action_end(2, vec![]),
            lambda_inputs(2, vec![1]),
            lambda_inputs(3, vec![4]),
        ]);
        let inputs: Vec<_> = records
            .iter()
            .filter(|r| r["kind"] == "lambda_inputs")
            .map(|r| (r["span"].as_u64().unwrap(), r["deps"].clone()))
            .collect();
        assert_eq!(inputs, vec![(2, json!([1])), (3, json!([4]))]);
        let dangling: Vec<_> = records
            .iter()
            .filter(|r| r["kind"] == "dangling")
            .map(|r| r["span"].as_u64().unwrap())
            .collect();
        assert_eq!(
            dangling,
            vec![3, 4],
            "an action that isn't in the log and its producer"
        );
        let stats = records.last().unwrap();
        assert_eq!(
            (stats["lambda_inputs"].as_u64(), stats["edges"].as_u64()),
            (Some(2), Some(2))
        );
        assert_eq!(
            integrity(&[
                action_end(1, vec![]),
                lambda_inputs(1, vec![]),
                footer(1, None)
            ]),
            json!([{
                "kind": "event_count_mismatch",
                "events": "lambda_inputs",
                "footer": 0,
                "stream": 1,
            }]),
            "the footer counts lambda inputs events too"
        );
        let alias = instant(
            buck2_data::ActionGraphAlias {
                id: 0,
                canonical: Some(Canonical::SpanId(1)),
                ..Default::default()
            }
            .into(),
        );
        let wrote_one_lambda_inputs = instant(
            buck2_data::ActionGraphFooter {
                action_ends: 1,
                lambda_inputs: 1,
                ..Default::default()
            }
            .into(),
        );
        assert_eq!(
            integrity(&[action_end(1, vec![]), alias, wrote_one_lambda_inputs]),
            json!([
                {"kind": "event_count_mismatch", "events": "aliases", "footer": 0, "stream": 1},
                {
                    "kind": "event_count_mismatch",
                    "events": "lambda_inputs",
                    "footer": 1,
                    "stream": 0,
                },
            ]),
            "a lost event of one kind is not hidden by an extra one of another"
        );
    }

    fn footer(
        action_ends: u64,
        incomplete: Option<buck2_data::action_graph_footer::Incomplete>,
    ) -> buck2_data::BuckEvent {
        buck2_data::BuckEvent {
            data: Some(buck2_data::buck_event::Data::Instant(
                buck2_data::InstantEvent {
                    data: Some(
                        buck2_data::ActionGraphFooter {
                            action_ends,
                            incomplete: incomplete.map(|i| i as i32),
                            ..Default::default()
                        }
                        .into(),
                    ),
                },
            )),
            ..Default::default()
        }
    }

    fn integrity(events: &[buck2_data::BuckEvent]) -> serde_json::Value {
        read(events).last().unwrap()["integrity"].clone()
    }

    #[test]
    fn test_integrity() {
        let complete = read(&[action_end(1, vec![]), footer(1, None)]);
        assert_eq!(complete.last().unwrap()["complete"], true);
        assert_eq!(
            integrity(&[action_end(1, vec![])]),
            json!([{"kind": "no_footer"}])
        );
        assert_eq!(
            integrity(&[action_end(1, vec![]), footer(2, None)]),
            json!([{
                "kind": "event_count_mismatch",
                "events": "action_ends",
                "footer": 2,
                "stream": 1,
            }])
        );
        assert_eq!(
            integrity(&[footer(5, Some(Incomplete::BuildFailed))]),
            json!([{"kind": "incomplete", "reason": "build_failed"}]),
            "no count check when the recorder says it is incomplete"
        );
        assert_eq!(
            integrity(&[action_end(2, vec![9]), footer(1, None)]),
            json!([{"kind": "dangling_references", "count": 1}])
        );
        let concurrent = |trace_ids: &[&str]| buck2_data::BuckEvent {
            data: Some(buck2_data::buck_event::Data::Instant(
                buck2_data::InstantEvent {
                    data: Some(
                        buck2_data::ConcurrentCommands {
                            trace_ids: trace_ids.iter().map(|id| (*id).to_owned()).collect(),
                        }
                        .into(),
                    ),
                },
            )),
            ..Default::default()
        };
        assert_eq!(
            integrity(&[
                concurrent(&["b", "a"]),
                action_end(1, vec![]),
                concurrent(&["a"]),
                footer(1, None)
            ]),
            json!([{"kind": "concurrent_commands", "trace_ids": ["a", "b"]}]),
            "each other command once, whether it was running first or started later"
        );
    }

    #[test]
    fn test_footer_without_newer_fields_is_read_from_json() {
        // What a Buck2 that writes neither `lambda_inputs` nor `nothing_reused` puts in a JSON
        // event log.
        let footer: buck2_data::ActionGraphFooter = serde_json::from_value(json!({
            "schema": 1,
            "incomplete": null,
            "action_ends": 2,
            "capture_us": 3,
            "tset_def_events": 0,
            "definitions_walk_us": 31,
            "structure_defs": 0,
            "aliases": 0,
        }))
        .unwrap();
        assert_eq!(footer.action_ends, 2);
        assert_eq!(footer.lambda_inputs, 0);
        assert!(
            !footer.nothing_reused,
            "a footer that does not say reads as one that could not tell"
        );
    }

    #[test]
    fn test_dangling_reference() {
        let records = read(&[action_end(2, vec![9])]);
        assert_eq!(records[1]["kind"], "dangling");
        assert_eq!(
            (
                records[1]["span"].as_u64(),
                records[1]["referenced_by"].as_u64()
            ),
            (Some(9), Some(2))
        );
        assert_eq!(records[2]["dangling"], 1);
    }

    #[test]
    fn test_unrecorded_log_is_an_error() {
        assert!(
            GraphReader::default()
                .event(&mut Vec::new(), &action_end(1, vec![]))
                .is_err(),
            "an action before any start event"
        );
        assert!(
            GraphReader::default().finish(&mut Vec::new()).is_err(),
            "no start event at all"
        );
    }
}

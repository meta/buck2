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

use anyhow::Context;
use buck2_e2e::prelude::*;
use buck2_e2e::utils::filter_event_roots;
use buck2_e2e::utils::filter_events;
use buck2_e2e::utils::json_get;
use serde_json::Value;
use serde_json::json;

/// `ActionGraphFooter.Incomplete` values.
const BUILD_FAILED: u64 = 1;
const FAIL_FAST: u64 = 2;

/// The `ActionExecution` span ends of the last command, keyed by action category, each with its
/// span's id as `span_id`.
async fn action_ends(buck: &Buck) -> anyhow::Result<BTreeMap<String, Value>> {
    let events = filter_event_roots(
        buck,
        &["Event", "data", "SpanEnd", "data", "ActionExecution"],
    )
    .await?;
    events
        .iter()
        .map(|event| {
            let mut end = event["Event"]["data"]["SpanEnd"]["data"]["ActionExecution"].clone();
            let category = end["name"]["category"]
                .as_str()
                .with_context(|| format!("No category in {end}"))?
                .to_owned();
            end["span_id"] = event["Event"]["span_id"].clone();
            Ok((category, end))
        })
        .collect()
}

async fn graph_events(buck: &Buck, name: &str) -> anyhow::Result<Vec<Value>> {
    filter_events(buck, &["Event", "data", "Instant", "data", name]).await
}

/// The one `name` event of the last command.
async fn graph_event(buck: &Buck, name: &str) -> anyhow::Result<Value> {
    let events = graph_events(buck, name).await?;
    let [event] = events.as_slice() else {
        anyhow::bail!("Expected one `{name}`, got {events:?}");
    };
    Ok(event.clone())
}

/// The records `buck2 log graph` exports from the last command's log.
async fn graph(buck: &Buck) -> anyhow::Result<Vec<Value>> {
    let out = buck.log(&["graph"]).await?;
    out.stdout
        .lines()
        .map(|line| serde_json::from_str(line).with_context(|| format!("Parsing `{line}`")))
        .collect()
}

/// The last record, which holds the export's statistics.
fn stats(records: &[Value]) -> anyhow::Result<&Value> {
    records.last().context("No records")
}

/// The records of `kind`, keyed by category.
fn by_category<'a>(records: &'a [Value], kind: &str) -> BTreeMap<&'a str, &'a Value> {
    records
        .iter()
        .filter(|r| r["kind"] == kind)
        .map(|r| (r["category"].as_str().unwrap_or_default(), r))
        .collect()
}

/// The action record of `category` and `identifier`.
fn action<'a>(records: &'a [Value], category: &str, identifier: &str) -> anyhow::Result<&'a Value> {
    records
        .iter()
        .find(|r| {
            r["kind"] == "action" && r["category"] == category && r["identifier"] == identifier
        })
        .with_context(|| format!("No `{category}` action `{identifier}`"))
}

/// The one element of a JSON array.
fn only(values: &Value) -> anyhow::Result<&Value> {
    let [value] = values.as_array().map(Vec::as_slice).unwrap_or_default() else {
        anyhow::bail!("Expected one element: {values}");
    };
    Ok(value)
}

fn of_kind<'a>(records: &'a [Value], kind: &str) -> Vec<&'a Value> {
    records.iter().filter(|r| r["kind"] == kind).collect()
}

#[buck_test]
async fn test_edges_join_by_span_id(buck: &Buck) -> anyhow::Result<()> {
    buck.build(&["//:copy", "--log-action-graph"]).await?;
    let ends = action_ends(buck).await?;
    let (write, copy) = (&ends["write"], &ends["copy"]);
    assert_eq!(
        copy["graph_producers"]["span_ids"],
        json!([write["span_id"]]),
        "the copy's producer ran in this command"
    );
    assert_eq!(copy["graph_producers"]["reused_ids"], json!([]));
    assert_eq!(
        write["graph_producers"]["span_ids"],
        json!([]),
        "the write has no producers"
    );
    Ok(())
}

#[buck_test]
async fn test_nothing_recorded_without_the_flag(buck: &Buck) -> anyhow::Result<()> {
    buck.build(&["//:copy"]).await?;
    let ends = action_ends(buck).await?;
    assert!(!ends.is_empty());
    assert!(
        ends.values()
            .all(|end| json_get(end, &["graph_producers"]).is_none())
    );
    Ok(())
}

#[buck_test]
async fn test_one_footer_counting_the_action_ends(buck: &Buck) -> anyhow::Result<()> {
    buck.build(&["//:copy", "--log-action-graph"]).await?;
    let start = graph_event(buck, "ActionGraphStart").await?;
    let footer = graph_event(buck, "ActionGraphFooter").await?;
    assert_eq!(start["schema"], 2);
    assert_eq!(footer["schema"], 2);
    assert_eq!(action_ends(buck).await?.len(), 2);
    assert_eq!(footer["action_ends"], 2);
    assert!(json_get(&footer, &["incomplete"]).is_none());
    Ok(())
}

#[buck_test]
async fn test_footer_marks_a_failed_build_incomplete(buck: &Buck) -> anyhow::Result<()> {
    buck.build(&["//:fail", "--log-action-graph"])
        .await
        .expect_failure();
    let footer = graph_event(buck, "ActionGraphFooter").await?;
    assert_eq!(footer["incomplete"], BUILD_FAILED);
    Ok(())
}

#[buck_test]
async fn test_footer_marks_fail_fast_incomplete(buck: &Buck) -> anyhow::Result<()> {
    buck.build(&["//:fail", "//:copy", "--fail-fast", "--log-action-graph"])
        .await
        .expect_failure();
    let footer = graph_event(buck, "ActionGraphFooter").await?;
    assert_eq!(footer["incomplete"], FAIL_FAST);
    Ok(())
}

#[buck_test]
async fn test_no_start_or_footer_without_the_flag(buck: &Buck) -> anyhow::Result<()> {
    buck.build(&["//:copy"]).await?;
    assert!(graph_events(buck, "ActionGraphStart").await?.is_empty());
    assert!(graph_events(buck, "ActionGraphFooter").await?.is_empty());
    Ok(())
}

#[buck_test]
async fn test_log_graph_exports_the_recorded_graph(buck: &Buck) -> anyhow::Result<()> {
    buck.build(&["//:copy", "--log-action-graph"]).await?;
    let records = graph(buck).await?;
    assert_eq!(records[0]["kind"], "header");
    let actions = by_category(&records, "action");
    assert_eq!(actions["copy"]["deps"], json!([actions["write"]["span"]]));
    let stats = stats(&records)?;
    assert_eq!(stats["kind"], "stats");
    assert_eq!(
        json!([stats["actions"], stats["edges"], stats["dangling"]]),
        json!([2, 1, 0])
    );
    assert_eq!(stats["schema"], 2);
    assert_eq!(stats["footer"]["action_ends"], 2);
    Ok(())
}

#[buck_test]
async fn test_log_graph_refuses_an_unrecorded_log(buck: &Buck) -> anyhow::Result<()> {
    buck.build(&["//:copy"]).await?;
    buck.log(&["graph"])
        .await
        .expect_failure()
        .assert_stderr_matches("no recorded action graph");
    Ok(())
}

#[buck_test]
async fn test_transitive_set_definitions(buck: &Buck) -> anyhow::Result<()> {
    buck.build(&["//:consume", "--log-action-graph"]).await?;
    let records = graph(buck).await?;
    let tsets: BTreeMap<String, &Value> = records
        .iter()
        .filter(|r| r["kind"] == "tset")
        .map(|r| (r["id"].to_string(), r))
        .collect();
    let l1 = action(&records, "write", "l1.txt")?;
    let l2 = action(&records, "write", "l2.txt")?;
    let consume = records
        .iter()
        .find(|r| r["kind"] == "action" && r["category"] == "consume")
        .context("No `consume` action")?;

    let outer = tsets[&only(&consume["tsets"])?.to_string()];
    assert_eq!(outer["own"], json!([l2["span"]]));
    let inner = tsets[&only(&outer["children"])?.to_string()];
    assert_eq!(inner["own"], json!([l1["span"]]));
    assert_eq!(inner["children"], json!([]));

    let stats = stats(&records)?;
    assert_eq!(
        json!([stats["dangling"], stats["dangling_tsets"]]),
        json!([0, 0])
    );
    assert_eq!(stats["footer"]["tset_def_events"], 2);
    assert_eq!(stats["tset_def_events"], 2);
    assert!(json_get(stats, &["footer", "incomplete"]).is_none());
    Ok(())
}

#[buck_test]
async fn test_nothing_is_defined_when_nothing_ran(buck: &Buck) -> anyhow::Result<()> {
    buck.build(&["//:copy"]).await?;
    buck.build(&["//:copy", "--log-action-graph"]).await?;
    let records = graph(buck).await?;
    let stats = stats(&records)?;
    assert_eq!(
        json!([stats["actions"], stats["structures"], stats["tsets"]]),
        json!([0, 0, 0])
    );
    assert_eq!(stats["footer"]["structure_defs"], 0);
    assert_eq!(
        stats["footer"]["nothing_reused"], false,
        "nothing ran, so nothing says what lies below"
    );
    assert_eq!(stats["complete"], true);
    Ok(())
}

#[buck_test]
async fn test_warm_rebuild_keeps_chains_connected(buck: &Buck) -> anyhow::Result<()> {
    buck.build(&["//:copy"]).await?;
    buck.build(&["//:copy2", "--log-action-graph"]).await?;
    let records = graph(buck).await?;
    let [copy2] = of_kind(&records, "action")[..] else {
        anyhow::bail!("Expected one action: {records:?}");
    };
    let [write] = of_kind(&records, "structure")[..] else {
        anyhow::bail!("Expected one structure: {records:?}");
    };
    assert_eq!(
        copy2["reused"],
        json!([write["id"]]),
        "the reused producer is defined by a structure"
    );
    assert_eq!(
        write["inputs_omitted"], true,
        "nothing ran under the reused producer"
    );
    assert_eq!(stats(&records)?["dangling_reused"], 0);
    Ok(())
}

#[buck_test]
async fn test_reused_action_between_two_that_ran_is_defined_in_full(
    buck: &Buck,
) -> anyhow::Result<()> {
    buck.build(&["//:join"]).await?;
    std::fs::write(buck.cwd().join("constant_src.txt"), "v2\n")?;
    std::fs::write(buck.cwd().join("other.txt"), "v2\n")?;
    buck.build(&["//:join", "--log-action-graph"]).await?;
    let records = graph(buck).await?;
    let actions = by_category(&records, "action");
    assert_eq!(
        actions.keys().copied().collect::<Vec<_>>(),
        ["constant", "join"],
        "the constant step re-ran with the same output, and the join ran"
    );
    let structures = by_category(&records, "structure");
    let pass_on = structures["pass_on"];
    assert_eq!(pass_on["inputs_omitted"], false);
    assert_eq!(
        pass_on["deps"],
        json!([actions["constant"]["span"]]),
        "the join waited on the constant step through the reused one"
    );
    assert_eq!(
        structures["copy"]["inputs_omitted"], true,
        "nothing ran under the copy"
    );
    assert!(
        !structures.contains_key("write"),
        "nothing under a definition without inputs"
    );
    assert_eq!(stats(&records)?["complete"], true);
    Ok(())
}

#[buck_test]
async fn test_reused_action_above_an_alias_of_an_action_that_ran_is_defined_in_full(
    buck: &Buck,
) -> anyhow::Result<()> {
    buck.build(&["//:join_alias"]).await?;
    std::fs::write(buck.cwd().join("constant_src.txt"), "v2\n")?;
    std::fs::write(buck.cwd().join("other.txt"), "v2\n")?;
    buck.build(&["//:join_alias", "--log-action-graph"]).await?;
    let records = graph(buck).await?;
    let actions = by_category(&records, "action");
    assert_eq!(
        actions.keys().copied().collect::<Vec<_>>(),
        ["constant_in_dyn", "join"],
        "the step bound inside the dynamic output re-ran with the same output, and the join ran"
    );
    let [alias] = of_kind(&records, "alias")[..] else {
        anyhow::bail!("Expected one alias: {records:?}");
    };
    assert_eq!(
        alias["canonical_span"], actions["constant_in_dyn"]["span"],
        "the alias stands for the step that ran"
    );
    let structures = by_category(&records, "structure");
    let pass_on = structures["pass_on"];
    assert_eq!(pass_on["inputs_omitted"], false);
    assert_eq!(
        pass_on["reused"],
        json!([alias["id"]]),
        "the join waited on the step that ran through the reused one and the alias"
    );
    let stats = stats(&records)?;
    assert_eq!(
        json!([stats["dangling"], stats["dangling_reused"]]),
        json!([0, 0])
    );
    assert_eq!(stats["complete"], true);
    Ok(())
}

#[buck_test]
async fn test_two_aliases_of_one_reused_action_both_stand_for_it(
    buck: &Buck,
) -> anyhow::Result<()> {
    buck.build(&["//:join_two"]).await?;
    std::fs::write(buck.cwd().join("constant_src.txt"), "v2\n")?;
    std::fs::write(buck.cwd().join("other.txt"), "v2\n")?;
    buck.build(&["//:join_two", "--log-action-graph"]).await?;
    let records = graph(buck).await?;
    let actions = by_category(&records, "action");
    assert_eq!(
        actions.keys().copied().collect::<Vec<_>>(),
        ["constant", "join_outputs"],
        "the constant step re-ran with the same output, and the join ran"
    );
    let structures = by_category(&records, "structure");
    let two = structures["two_in_dyn"];
    let aliases = of_kind(&records, "alias");
    assert_eq!(
        aliases
            .iter()
            .map(|alias| &alias["canonical_id"])
            .collect::<Vec<_>>(),
        [&two["id"], &two["id"]],
        "each of the two declared outputs stands for the one reused action that wrote both"
    );
    let mut waited_for = actions["join_outputs"]["reused"]
        .as_array()
        .context("No `reused`")?
        .clone();
    let mut alias_ids: Vec<Value> = aliases.iter().map(|alias| alias["id"].clone()).collect();
    waited_for.sort_by_key(Value::as_u64);
    alias_ids.sort_by_key(Value::as_u64);
    assert_eq!(waited_for, alias_ids, "the join refers to both outputs");
    assert_eq!(two["inputs_omitted"], false);
    assert_eq!(
        two["deps"],
        json!([actions["constant"]["span"]]),
        "the join waited on the constant step through both aliases and the reused action"
    );
    let stats = stats(&records)?;
    assert_eq!(
        json!([stats["dangling"], stats["dangling_reused"]]),
        json!([0, 0])
    );
    assert_eq!(stats["complete"], true);
    Ok(())
}

#[buck_test]
async fn test_warm_rebuild_omits_the_contents_of_tsets_with_nothing_run_below(
    buck: &Buck,
) -> anyhow::Result<()> {
    buck.build(&["//:consume_mixed"]).await?;
    std::fs::write(buck.cwd().join("leaf_src.txt"), "v2\n")?;
    buck.build(&["//:consume_mixed", "--log-action-graph"])
        .await?;
    let records = graph(buck).await?;
    let actions = by_category(&records, "action");
    assert_eq!(
        actions.keys().copied().collect::<Vec<_>>(),
        ["consume", "src_leaf"],
        "the copy of the edited source and its consumer ran"
    );
    let tsets: BTreeMap<String, &Value> = records
        .iter()
        .filter(|r| r["kind"] == "tset")
        .map(|r| (r["id"].to_string(), r))
        .collect();
    let outer = tsets[&only(&actions["consume"]["tsets"])?.to_string()];
    assert_eq!(
        outer["contents_omitted"], false,
        "the copy that ran is below the consumed tset"
    );
    let children = outer["children"].as_array().context("No children")?;
    let (ran, untouched): (Vec<&Value>, Vec<&Value>) = children
        .iter()
        .map(|id| tsets[&id.to_string()])
        .partition(|tset| tset["own"] == json!([actions["src_leaf"]["span"]]));
    let ([ran], [untouched]) = (&ran[..], &untouched[..]) else {
        anyhow::bail!("Expected one child tset holding the copy and one other: {children:?}");
    };
    assert_eq!(ran["contents_omitted"], false);
    assert_eq!(
        untouched["contents_omitted"], true,
        "nothing below the other leaf's tset ran"
    );
    assert_eq!(untouched["children"], json!([]));
    let stats = stats(&records)?;
    assert_eq!(
        json!([
            stats["dangling"],
            stats["dangling_tsets"],
            stats["dangling_reused"]
        ]),
        json!([0, 0, 0])
    );
    assert_eq!(
        stats["footer"]["nothing_reused"], false,
        "the other leaf's file was built by the first command"
    );
    assert_eq!(stats["complete"], true);
    Ok(())
}

#[buck_test]
async fn test_cold_build_says_nothing_was_reused_whatever_its_tsets_omit(
    buck: &Buck,
) -> anyhow::Result<()> {
    buck.build(&["//:consume_src", "--log-action-graph"])
        .await?;
    let records = graph(buck).await?;
    let [tset] = of_kind(&records, "tset")[..] else {
        anyhow::bail!("Expected one tset: {records:?}");
    };
    assert_eq!(
        tset["contents_omitted"], true,
        "the tset holds a source file: nothing below it is built"
    );
    let stats = stats(&records)?;
    assert_eq!(
        stats["footer"]["nothing_reused"], true,
        "so a tset without contents hides no action from a reader"
    );
    assert_eq!(stats["complete"], true);
    Ok(())
}

#[buck_test]
async fn test_warm_rebuild_through_a_dynamic_output_alias(buck: &Buck) -> anyhow::Result<()> {
    buck.build(&["//:copy_dyn"]).await?;
    buck.build(&["//:copy_dyn2", "--log-action-graph"]).await?;
    let records = graph(buck).await?;
    let [copy] = of_kind(&records, "action")[..] else {
        anyhow::bail!("Expected one action: {records:?}");
    };
    let [alias] = of_kind(&records, "alias")[..] else {
        anyhow::bail!("Expected one alias: {records:?}");
    };
    let [write] = of_kind(&records, "structure")[..] else {
        anyhow::bail!("Expected one structure: {records:?}");
    };
    assert_eq!(
        copy["reused"],
        json!([alias["id"]]),
        "the copy refers to the output by the id of its declared key"
    );
    assert_eq!(
        alias["canonical_id"], write["id"],
        "the alias stands for the reused write"
    );
    assert_eq!(write["inputs_omitted"], true, "nothing ran under the write");
    let stats = stats(&records)?;
    assert_eq!(stats["dangling_reused"], 0);
    assert_eq!(stats["complete"], true);
    Ok(())
}

#[buck_test]
async fn test_dynamic_output_alias(buck: &Buck) -> anyhow::Result<()> {
    buck.build(&["//:copy_dyn", "--log-action-graph"]).await?;
    let records = graph(buck).await?;
    let actions = of_kind(&records, "action");
    let copy = actions
        .iter()
        .find(|a| a["category"] == "copy")
        .context("No `copy` action")?;
    let [alias] = of_kind(&records, "alias")[..] else {
        anyhow::bail!("Expected one alias: {records:?}");
    };
    assert_eq!(
        copy["reused"],
        json!([alias["id"]]),
        "the copy refers to the output by the id of its declared key"
    );
    assert!(
        actions.iter().any(|a| a["span"] == alias["canonical_span"]),
        "the bound action ran"
    );
    let stats = stats(&records)?;
    assert_eq!(
        json!([stats["dangling"], stats["dangling_reused"]]),
        json!([0, 0])
    );
    assert_eq!(stats["structures"], 0);
    assert_eq!(stats["footer"]["aliases"], 1);
    Ok(())
}

/// The `deps` of the lambda inputs record of the action of `category` and `identifier`.
fn lambda_deps<'a>(
    records: &'a [Value],
    category: &str,
    identifier: &str,
) -> anyhow::Result<&'a Value> {
    let span = &action(records, category, identifier)?["span"];
    let [inputs] = records
        .iter()
        .filter(|r| r["kind"] == "lambda_inputs" && &r["span"] == span)
        .collect::<Vec<_>>()[..]
    else {
        anyhow::bail!("Expected one lambda inputs record for span {span}: {records:?}");
    };
    Ok(&inputs["deps"])
}

/// The spans of the `write` actions of `identifiers`, sorted.
fn write_spans(records: &[Value], identifiers: &[&str]) -> anyhow::Result<Value> {
    let mut spans = identifiers
        .iter()
        .map(|id| {
            action(records, "write", id)?["span"]
                .as_u64()
                .context("No span")
        })
        .collect::<anyhow::Result<Vec<_>>>()?;
    spans.sort_unstable();
    Ok(json!(spans))
}

#[buck_test]
async fn test_dynamic_output_action_waited_for_what_its_lambda_read(
    buck: &Buck,
) -> anyhow::Result<()> {
    buck.build(&["//:dyn", "--log-action-graph"]).await?;
    let records = graph(buck).await?;
    assert_eq!(
        action(&records, "write", "dyn_output")?["deps"],
        json!([]),
        "the bound write declares no inputs"
    );
    assert_eq!(
        lambda_deps(&records, "write", "dyn_output")?,
        &write_spans(&records, &["dyn_input"])?,
        "it waited for the file its lambda read"
    );
    let stats = stats(&records)?;
    assert_eq!(stats["footer"]["lambda_inputs"], 1);
    assert_eq!(stats["complete"], true);
    Ok(())
}

#[buck_test]
async fn test_lambda_inputs_follow_dynamic_values(buck: &Buck) -> anyhow::Result<()> {
    buck.build(&["//:dyn_value", "--log-action-graph"]).await?;
    let records = graph(buck).await?;
    assert_eq!(
        lambda_deps(&records, "write", "value_output")?,
        &write_spans(&records, &["value_input"])?,
        "the lambda that wrote it waited for the value of another, which read the file"
    );
    assert_eq!(stats(&records)?["complete"], true);
    Ok(())
}

#[buck_test]
async fn test_lambda_inputs_follow_the_lambda_that_created_the_lambda(
    buck: &Buck,
) -> anyhow::Result<()> {
    buck.build(&["//:dyn_nested", "--log-action-graph"]).await?;
    let records = graph(buck).await?;
    assert_eq!(
        lambda_deps(&records, "write", "nested_inner")?,
        &write_spans(&records, &["nested_mid", "nested_input"])?,
        "the inner lambda read the middle file, and the outer lambda that created it read the input"
    );
    assert_eq!(
        lambda_deps(&records, "copy", "nested_output")?,
        &write_spans(&records, &["nested_input"])?,
        "the outer lambda read the input"
    );
    assert_eq!(stats(&records)?["complete"], true);
    Ok(())
}

#[buck_test]
async fn test_reused_dynamic_output_action_is_defined_with_what_its_lambda_read(
    buck: &Buck,
) -> anyhow::Result<()> {
    buck.build(&["//:join_dyn"]).await?;
    std::fs::write(buck.cwd().join("constant_src.txt"), "v2\n")?;
    std::fs::write(buck.cwd().join("other.txt"), "v2\n")?;
    buck.build(&["//:join_dyn", "--log-action-graph"]).await?;
    let records = graph(buck).await?;
    let actions = by_category(&records, "action");
    assert_eq!(
        actions.keys().copied().collect::<Vec<_>>(),
        ["constant", "join"],
        "the constant step re-ran with the same output, and the join ran"
    );
    let write = records
        .iter()
        .find(|r| r["kind"] == "structure" && r["identifier"] == "dyn_constant_output")
        .with_context(|| format!("No structure for the bound write: {records:?}"))?;
    assert_eq!(write["inputs_omitted"], false);
    assert_eq!(
        write["deps"],
        json!([actions["constant"]["span"]]),
        "the reused write waited for the constant step, which its lambda read"
    );
    assert_eq!(stats(&records)?["complete"], true);
    Ok(())
}

#[buck_test]
async fn test_complete_build_is_complete(buck: &Buck) -> anyhow::Result<()> {
    buck.build(&["//:consume", "--log-action-graph"]).await?;
    let records = graph(buck).await?;
    let stats = stats(&records)?;
    assert_eq!(stats["complete"], true);
    assert_eq!(stats["integrity"], json!([]));
    Ok(())
}

#[buck_test]
async fn test_bxl_writes_a_footer(buck: &Buck) -> anyhow::Result<()> {
    buck.bxl(&["//graph.bxl:main", "--log-action-graph"])
        .await?;
    let start = graph_event(buck, "ActionGraphStart").await?;
    let footer = graph_event(buck, "ActionGraphFooter").await?;
    assert_eq!(start["schema"], 2);
    assert_eq!(footer["schema"], 2);
    assert_eq!(footer["action_ends"], 2);
    assert!(json_get(&footer, &["incomplete"]).is_none());
    Ok(())
}

---
id: action_graph
title: Recorded Action Graph
---

buck2 can record, in a build's event log, which actions waited for which: the
graph of the actions the command ran and what each of them depended on. With
those edges in the log, a tool can recompute the critical path after the build,
ask what would change if one step got faster, or compare two builds. retrace,
in `tools/retrace`, is one such tool.

## Recording the graph

Turn on the [Buck setting](../../concepts/buck_settings.md)
`event_log.action_graph`. For one command:

```sh
buck2 --setting event_log.action_graph=true build //:target
```

For every command, in a `.bucksettings.local.toml`:

```toml
[event_log]
action_graph = true
```

`buck2 build`, `run`, `install`, `test` and `bxl` record the graph when the
setting is on. It is off by default, and nothing is recorded then. The graph
is written to the command's event log and nowhere else.

## Reading the graph

`buck2 log graph` prints the graph recorded in an event log as
[JSON Lines](https://jsonlines.org/). Like the other `buck2 log` commands, it
reads the last command's log, or the one you name with a path, `--recent` or
`--trace-id`. A log with no recorded graph is an error. The records can change
from one version of Buck2 to the next, as the event log itself can.

```sh
# Is the graph complete, and if not, why not?
buck2 log graph | tail -n 1 | jq '{complete, integrity}'

# The actions that ran, with how many of the producers each lists directly
# also ran. Producers that arrive through a transitive set are not counted.
buck2 log graph | jq -c 'select(.kind == "action") | {identifier, deps: (.deps | length)}'
```

### Ids

Records refer to each other by three kinds of id:

- An action that ran in this command is named by its `span`: the span id of
  its `ActionExecution` event. An action whose result came from a cache has
  such an event, and counts as having run.
- A producer that this command did not run is named by a per-command reused
  `id`: the daemon still had its result from an earlier command, or another
  command sharing the daemon ran it.
- A transitive-set projection, a tset for short, is named by a per-command
  tset `id`. Records refer to a tset by its id instead of listing its contents.

### Records

Every line is an object with a `kind`. In these descriptions, below an action
or a tset means among what it depends on, directly or indirectly: its
producers, their producers, and so on. In output order:

- `header`, first: the recorded `command`.
- `action`, one per action that ran, in event order: its `span`, `key`,
  `category` and `identifier`; `deps`, the spans of its producers that ran in
  this command; `reused`, the ids of its producers that this command didn't
  run; and `tsets`, the ids of the transitive-set projections among its inputs.
- `tset`, after the actions, one per transitive-set projection, by `id`: its
  `display_key` (for display only: it is truncated, and two tsets can share
  it), its `own` producer spans, its `reused` producer ids and its `children`
  tset ids. A big definition is split across events in the log; this record
  merges them. `contents_omitted` is true when nothing below the tset ran in
  this command, so its contents weren't recorded. When
  `stats.footer.nothing_reused` is true, every action below the actions that
  ran also ran in this command, and such a tset has no built file below it.
- `structure`, one per reused action that the graph refers to: its reused
  `id`, `key`, `category`, `identifier`, `deps`, `reused` and `tsets`, as for
  `action`, including what its lambdas read if a dynamic output created it.
  `inputs_omitted` is true when nothing below it ran in this command, so its
  inputs weren't recorded: nothing below it can be on this command's critical
  path.
- `alias`: a reused `id` and `key` that consumers refer to for an output bound
  inside a dynamic output, with the action it stands for: `canonical_span` if
  that action ran, otherwise `canonical_id`.
- `lambda_inputs`, one per action that ran and that a dynamic output created,
  when its lambdas read anything: the action's `span` and, in `deps`, `reused`
  and `tsets` as for `action`, the producers of what the dynamic output's
  lambdas read. The action waited for those too, though they aren't its inputs.
  Only what a lambda is declared to read is recorded. A BXL script can also
  wait on its own, at its top level or in a dynamic output's lambda, for a
  build it starts or a dynamic value it resolves. An action it declares
  afterwards waited for that as well, and the graph has no edge for it:
  `complete` does not vouch for it.
- `dangling`: a `span` that the graph refers to but that no action in the log
  has, with one action span that refers to it in `referenced_by` (0 when only
  other records refer to it).
- `dangling_tset`: a tset `id` that is referred to but never defined.
- `dangling_reused`: a reused `id` that is referred to but has no `structure`
  or `alias`.
- `stats`, last: counts of `actions`, `edges` (entries in the `deps` of actions
  and lambda inputs), `reused` (entries in their `reused`), `lambda_inputs`,
  `tsets` (of which `tsets_contents_omitted`), `tset_def_events`, `structures`
  (of which `structures_inputs_omitted`), `aliases`, `dangling` spans,
  `dangling_tsets` and `dangling_reused`; the recording's `schema`; the
  `footer` the build wrote, or null if the log has none; `integrity`, the
  reasons the graph can't be trusted as complete; and `complete`, true when
  there are none.

### Integrity

Each reason in `stats.integrity` has a `kind`:

- `no_footer`: the recorder did not write its footer: the command was
  interrupted, or the log was cut off.
- `incomplete`: the recorder says it can't vouch for the graph, with the
  `reason`, for example a failed build. The event count check is skipped then.
- `event_count_mismatch`: the `footer` says it wrote a different number of
  graph events of one kind than the log has (`stream`). `events` names the
  kind by its count in the footer, for example `lambda_inputs`.
- `dangling_references`: `count` references point at nothing in the log.
- `concurrent_commands`: other commands, by `trace_ids`, shared the daemon while
  this one ran. Actions they ran show up here as reused; their own logs record
  them. Edges can be missing from this graph too: a reused action or tset is
  recorded with its inputs only when buck2 re-checked it for this command. One
  that another command re-checked first is recorded here without them, even if
  an action below it ran in this command.

## In the event log

The records above are read from these events, defined in
`app/buck2_data/data.proto`:

- `ActionGraphStart`, when a recorded command starts, with the `schema`: 2.
  A recording of schema 1 has no `ActionGraphLambdaInputs`: it does not have
  what a dynamic output's lambdas read.
- `ActionExecutionEnd.graph_producers`: the producers of each action's inputs.
- `TransitiveSetProjectionDef`, `ActionGraphStructureDef` and
  `ActionGraphAlias`, written after the command: the definitions of the tsets,
  reused actions and aliases the graph refers to.
- `ActionGraphLambdaInputs`, written after the command, for each action that
  ran and that a dynamic output created: the producers of what its lambdas read.
  A reused action's `ActionGraphStructureDef` includes them instead.
- `ConcurrentCommands`, when other commands shared the daemon.
- `ActionGraphFooter`, last, with counts of what was written, the recording's
  own cost, whether anything below the actions that ran was reused, and the
  reason if the graph is incomplete.

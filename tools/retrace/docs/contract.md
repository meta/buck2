# The honesty contract

Every number retrace emits — a `--json` topic, a `--stats` line, a GUI
panel — travels inside a light envelope that says what the number is
worth. Presenters may summarize the envelope; they may not drop it.
This is the working rule that kept two independent implementations in
microsecond agreement across six corpora: when a tool cannot compute
something honestly, it says so instead of printing a plausible value.

Adapted (lightened) from traceviewer-v2's `AnalysisResult`/`Capability`
contract; credit to that design for the status/coverage/limitations
separation and the no-stored-percentages rule.

## The envelope

```json
{
  "status": "available" | "partial" | "refused",
  "bound":  "lower" | "upper",          // optional, see below
  "coverage": [
    {"scope": "actions-with-graph-nodes", "numerator": 294971, "denominator": 294982},
    {"scope": "graph-rows-declared", "numerator": 1425673, "denominator": 1425673}
  ],
  "limitations": ["11 actions have no graph node (dynamic outputs?)"]
}
```

- **status** — `available`: the full input supported the computation.
  `partial`: the value is real but some of the input was unusable; every
  gap is counted in `coverage` and named in `limitations`. `refused`:
  no value at all, `limitations` says why. A capture known to be
  incomplete — no footer, a nonfinal footer, footer counts that
  disagree with what was recorded, or a log that stopped decoding —
  makes every topic at best `partial`, including topics that never
  read the graph. A capture whose
  completeness was never recorded, or that was never enabled, is not a
  gap. One decision (`quality.rs`) makes every envelope, the `--stats`
  text and the GUI chips agree.
- **bound** — present only when the labelled quantity is provably a
  bound, not an estimate: a critical path computed while some trace
  rows lack graph nodes is a *lower* bound and is labelled as one. A
  saving obtained by replaying that same partial graph is not a bound
  in either direction — a missing edge can raise or lower it — so
  what-if, cp-rank and findings envelopes never carry `bound`; on a
  partial graph they say the saving is conditional on the captured
  graph. `lower` is claimed only when every graph gap is an omission
  (a missing row, edge or line): contradictory/surplus counts and a
  repaired cycle are not, so neither justifies a lower bound. A graph whose pairing with
  the trace could not be checked keeps the bound and says so. A bound
  is not a degraded estimate; it is the strongest true statement
  available.
- **coverage** — counted numerator/denominator pairs per named scope.
  Percentages are never stored; presenters derive them, so a rounded
  "100%" can never mask a nonzero gap.
- **limitations** — human-readable, machine-carried strings. The GUI
  renders them as compact health chips with drill-in — never inline
  text walls, never silently dropped.

## Graph scope is separate from capture integrity

`--log-action-graph` records schema 2. It records every action that ran with its direct
inputs, and after the command it defines the reused actions and transitive sets those
inputs refer to. A reused action or set with an action that ran somewhere below it gets
a full definition, with its own inputs; the others the recording refers to are named
without their inputs (`inputs_omitted`, `contents_omitted`), because everything under
them took no time in that command. An action that a dynamic output created is also recorded
with what the dynamic output's lambdas read: it waited for those too, though they are not
among its inputs. A command where no action ran records no definitions.

Retrace reads schemas 1 and 2: only a schema-2 recording has what a dynamic output's
lambdas read. Any other declared schema fails closed, by name. Start and
footer must agree. A capture where actions ran and no reused producer was defined is the
command's whole graph (scope `full`). A tset recorded without its contents can hide reused
producers, so it scopes the capture too, unless the footer says that nothing below the
actions that ran was reused (`nothing_reused`): such a tset has no built file below it.
Otherwise the capture is scoped to what the actions that ran depend on
(`current_action_ancestors`), which includes a command where nothing ran.
Completeness follows `buck2 log graph`: the footer is present and does not mark the graph
incomplete, its action-end, tset-definition, structure, alias and lambda-input counts match
the stream, and nothing referenced is undefined. A trace converted before lambda inputs
were counted has neither count of them, and is held to the other four.

Retrace full graphs retain `kind:"full", enc:2`. Activity graphs use
`kind:"current_action_ancestors", enc:3` and preserve scope in `dep_capture` metadata.
Older readers reject `enc:3`; new readers reject inconsistent kind/encoding/scope.
An intact scoped capture can have zero nodes on a no-touch command.

Current-action critical-path and replay results remain available with their normal
bounds when the scoped capture is intact. They carry a scope note and
`graph_scope:"current_action_ancestors"`; intentionally omitted non-current graph
regions are not an integrity failure. Whole-build descendant/fanout reports are
scope-limited and marked partial. Missing or contradictory records still degrade
claims under the normal rules. No historical duration is assigned to a structural
node. Optional `structure_wall_time_us` measures the producer's successful
structural walk, not action time or client log draining, and never enters the DAG.

## Refusals (loud, never silent)

- A dependency graph without a supported encoding stamp (`enc:2` full,
  `enc:3` current-action ancestors): refused. Analyzing a flattened graph as if it
  were the real one produces confident nonsense.
- A trace whose graph references transitive-set join rows that no row
  defines, when the log reports no dropped lines: the capture is
  corrupt or was written by a mismatched producer — refused. (With a
  torn tail on record, the gaps are counted as dangling instead and the
  result degrades to `partial`; a killed build is not corruption.)
- An ambiguous `--run` selector over an appended multi-run trace:
  refused, listing the candidates. Guessing the run would silently
  analyze the wrong build.
- A dependency graph that contains a cycle: refused. Deleting rows from
  a real build graph cannot create a cycle, so a cycle means the file
  is corrupt or two different actions share one name.
  `--repair-cycles` drops the edges that close each cycle instead;
  every result built on that graph is then `partial`, carries no
  `bound`, counts the kept edges in `coverage`, and says it was
  computed on a repaired graph.

## Ingest outputs

### Commands without completed actions

Validated command metadata does not require action rows. Run selection uses
invocation identity, including for queries, no-op builds and failures before
execution. Overview, health and command-profile remain available; action-only
topics return a refused envelope explaining that they are not applicable.
No synthetic actions are invented. An explicitly activity-scoped graph may be
empty; otherwise a graph requires recorded action or structural evidence.
Absence of actions is not itself
evidence of capture truncation; existing source and profile limits still apply.

Native ingestion uses recognized terminal-response contracts for outcomes.
The omitted deprecated proto3 `CommandEnd.is_success` scalar is not proof of
failure. Missing or unrecognized results remain unknown unless another reliable
signal establishes an outcome. A retained terminal diagnostic is bounded to
16 KiB and is not query stdout or a reconstructed test report. Converter cache
versioning prevents reuse of older output with different outcome semantics.

An ingest stages one file beside its final name, `<Command ID>.retrace`: the
execution evidence store, the rows of the trace, the tables that a load reads,
the dependency graph when available, and a note of what the conversion had to
say and which log it is of. After validation, publication is one rename. A
validation refusal leaves an existing conversion unchanged and removes its
staging file. A conversion that a later open of the same log may reuse names
that log in its note; one of a log that was short of the whole build, or that
changed while it was converted, names none and is converted again.

A per-command writer lock serializes conversions of the same command in one
output directory. A reader that starts after ingest returns sees one whole
conversion. A reader that has the file open during publication goes on reading
the file it opened. A file that is cut, that is longer than its header says, or
whose tables are not the bytes that were written is not read: opened through
its log it is converted again, and opened by its path it is refused. The same
holds for a file of another format, and for one that another version of the
converter made. It holds too for a file in which a row that is not the row of
an action was changed: those rows are read at every open. The rows of actions,
and the record of what each action ran, are read one at a time when one is
asked for, and are not held to the bytes that were written.
The trace and the graph of a conversion are held together by the
`capture` stamp both headers carry. The stamp names the conversion, not the bytes
it wrote: it is derived from the event log's own bytes, the converter's version and
the options that change what is written. The same log converted again by the same
converter carries the same stamp, and the files are interchangeable. A log that
changed while it was read gets a stamp no other conversion has. The stamp does not
vouch for a converted file that was changed afterwards. `--json` prints it as
`trace.capture` (null for a trace with none), so that a caller can tell whether it
has already handled this log with this converter. The execution-store reader
also verifies run, capture stamp and `StoreInfo` against the trace before exposing
recorded commands or output streams. A trace
and a graph whose stamps differ, or of which only one is stamped, are
refused as a pair: the graph is left out with a warning. A pair that
carries no stamp at all still loads. A graph header naming a different run than
the selected trace run is refused the same way.

### The tests of a `buck2 test` command

The event log of a `buck2 test` command records each test listing and each test
process. A conversion keeps one row for each beside the rows of the actions:
`ph:"X"`, `cat:"test"`. Its name is `<target> (test listing)`, `<target> (test:
<case>)` for a process that was started to run one test case, `<target> (test:
N cases)` for one that was started to run several, or `<target> (test)` for one
whose start names no test case. A second row of one name has ` ~2` after the
name, a third ` ~3`, as the rows of actions have. Its `args` are those of an
action's row where the log has them: the command line, where the command ran,
its exit code and peak memory, and the executor's stages under the test's
span. `args.failed` is true for a listing or a process whose command failed,
and for a process of which a test case ended as `fail`, `fatal` or `timeout`,
whatever the exit code of its command. `args.error_kind` is there only where
the command itself failed. `args.src` is `test_listing` or `test_run`, and
`args.test` holds what only a test has:

| Key | Meaning |
|---|---|
| `what` | `listing` or `run` |
| `suite` | the test target, as the log names it |
| `cases` | how many test cases the process was started to run |
| `results` | `[name, status, duration_us]` for each of those test cases, 5,000 at most: of more, those that failed come first, then the others that did not pass |
| `results_omitted` | how many test cases `results` leaves out, where it leaves any out |
| `statuses` | how many test cases ended in each way, by the name of the status |
| `case_us` | the sum of the durations that the test framework reports for the cases |
| `instructions_user`, `instructions_kernel` | the CPU instructions of the command |

A listing has `what`, `suite` and the instruction counts only, and a key is
absent where the log does not have what it holds. In `results`, `status` and
`duration_us` are null for a test case that no result names, and `duration_us`
is null for a result that gives none. A status is named as the test framework
names it: `pass`, `fail`, `skip`, `omitted`, `fatal`, `timeout`, `unknown`,
`rerun`, `listing_success`, `listing_failed`, `infra_failure` or `not_set`, and
`status_<n>` for a number that has no name here. `results` is in the log's
order. Where a process was started to run more than 5,000 test cases, there
are three groups, each in the log's order: first the test cases that failed
(`fail`, `fatal`, `timeout`), then the others that did not pass (skipped,
omitted, with no result, and so on), then those that passed. So a test case
that failed is left out only where more than 5,000 failed.

`args.maxrss`, in the row of a test as in the row of an action, is the peak
memory of the command, in bytes. For a command that ran on the build machine it
is the highest sampled reading of the memory charged to the command's own
control group. For one that ran remotely it is what the worker reports. It is
not a resident set size.

A result names its target and its test case, not the process that ran it. It
goes to a process of that target that was started to run the case and has no
result for it yet: the one that ended most recently before the result's time,
or else the one that started most recently before it. A result that names the
target alone, or the case `main` where no process of the target was started to
run a case of that name, is of a whole listing or process: it is counted, and
is no test case. A result that fits no process is counted and is given to
none. A listing or a process whose start or end the log lacks, that was
cancelled, or whose duration is more than a trace holds, has no row and is
counted. So is a result that the log gives no time. Nothing is guessed.

`run_end.args.tests` says what the tests of the command were. A log with no
test listing, no test process and no test result has no such key. A log whose
tests all lack an end, or that has only results of whole processes, has the key
with `processes: 0`.

| Key | Meaning |
|---|---|
| `processes`, `listings` | how many rows there are of each |
| `cases`, `statuses`, `case_us` | as in a row, over all test processes |
| `unattributed` | results of test cases that fit no process |
| `unattributed_statuses` | how many of those results say each status, by the name of the status; absent where there is none |
| `whole` | results that are of a whole listing or process |
| `whole_statuses` | how many of those results say each status, by the name of the status; absent where there is none |
| `torn` | listings and processes that have no row: see above; absent where there is none |
| `cached` | processes whose result a cache served, which did not run; absent where there is none |
| `start_us`, `end_us` | the first start and the last end of a listing or a process |
| `process_start_us`, `process_end_us` | the same of the processes alone |
| `ran_start_us`, `ran_end_us` | the first start and the last end of a process's command executing |
| `at_once` | the most processes whose commands were executing at one time |
| `process_us` | the sum of the time that those commands executed |
| `session`, `session_id`, `exit` | the test session, and the test runner's exit code |

`start_us`, `end_us`, `process_start_us`, `process_end_us`, `ran_start_us` and
`ran_end_us` are instants: microseconds since the epoch, as a row's `ts` is.
`case_us` and `process_us` are lengths, in microseconds.

A process's command executes for as long as the executor's stages under its
span say (`Local.Execute`, `Local.WorkerExecute`, `Re.Execute`), which is
shorter than its row: the row starts with the wait for a slot and for the
inputs. A command that was stopped and started again executed twice, and both
times count in `at_once` and `process_us`. A log with no such stage has no
`ran_start_us`, `ran_end_us`, `at_once` or `process_us`, and any other time or
name is absent where the log does not have it.

Tests are not actions. The counts of actions, of failures and of cache hits,
the cache figures, the dependency graph, the action model's critical path, the
per-action tables and the in-flight chart are what they are without the tests.
The timeline does show the tests, in the lanes that the actions leave free.
Each action is in the lane that it has without the tests, and each test, in the
order of their starts, is in the lowest lane that no action and no earlier test
is in at any time from its start to its end: so a lane reads from the build to
the tests that follow it. A test that fits no lane of the actions has a lane
after them. The rows of a trace are kept lane by lane, so the row number of an
action (`action_index`, `--action=action:N`) counts the tests in lower lanes
and earlier in its own lane, and `trace.file_layout_lanes` counts the lanes
that tests alone are in.

The time axis starts at the earliest bar and reaches the end of the last one,
tests included: where a test starts before the first action, a time on the
axis is told from the start of that test. A test process whose command failed,
or of which a test case failed, is drawn as a failed action is. A step of the
critical path that Buck reports opens a test only where the step names that
test's span: none is matched by its time or by its name.

`--json` prints `run_end.args.tests` as `trace.tests`. For a command that ran
actions, the overview (`--stats`, `--json=overview` and the Overview window)
has a `Tests` row after `Actions run`, and a `Test session` row where the log
names the session. Its `Total time` row also says how long it was from the
first start of a test to the last end of one, and its `Result` row how many
test cases failed (`fail`, `fatal` or `timeout`).

For a command that ran tests and no action, `--stats` and `--json=overview`
print the report of a command, as they do for any command that ran no action:
`Command ID`, `Invocation`, `Outcome`, `Command`, `Command span` and the
recorded phases, then the `Tests` and `Test session` rows, and last `Action
analyses`, which says that they do not apply. That report has no `Total time`
and no `Result` row. The Overview window of such a command has the rows of the
overview, with the `Tests` rows after `Actions run` and with `Total time` and
`Result` as above, and without the `Action wall sum` and `Action model CP`
rows, which have nothing to say of a command that ran no action.

`--summary` prints a line for the tests after the line for the actions.

### What Buck2's memory-pressure scheduler did

Buck2 watches the memory pressure on the control group of everything it runs.
Under pressure it holds back a command that is about to start, and it stops one
that is running: it freezes the command, or it kills it and runs it again
later. Its event log records each such decision as an instant, and a reading
of memory now and then. A conversion keeps the decisions in the rows of the
commands they are about, an action's or a test's, as `args.guard`:

| Key | Meaning |
|---|---|
| `version` | 1 |
| `holds` | `[what, offset_us, duration_us]` for each stretch for which the command was held, in time order; `what` is `delayed_start`, `stopped` or `frozen` |
| `discarded` | `[offset_us, duration_us]` for each run of the command that was killed and run again; absent where there is none |
| `events` | the decisions about the command, in time order |
| `held_us` | how long the command was held: the holds, clipped to the row, with no stretch counted twice |
| `discarded_us` | what the discarded runs lasted, together |
| `unpaired` | how many of the decisions made no hold; absent where every one did |

An offset is from the row's `ts`. Each of `events` has:

| Key | Meaning |
|---|---|
| `kind` | Buck2's name for the decision, in lower case: `wake_delayed_start`, `suspend_kill`, `wake_retry`, `suspend_freeze` or `wake_unfreeze` |
| `offset_us` | the time that the scheduler gives the decision, not the time at which the log took it in |
| `unpaired` | `true` for a decision that made no hold; absent otherwise |
| `run_offset_us`, `ran_us` | for a kill: when the run that it stopped started, and how long that run lasted, where the row has that run. A command takes time to stop, so the run can end after the kill. Where the command was killed before it ran, the run starts after the kill |
| `memory`, `memory_peak` | the memory charged to the command's own control group at that time, and the most it had reached, in bytes; absent where the event has none |
| `all_memory` | the memory charged to Buck2 and everything it ran, in bytes: file cache that the kernel can drop is part of it |
| `pressure` | the memory pressure on Buck2 and everything it ran: the kernel's figure, a percentage |
| `running`, `suspended` | how many commands were running, and how many were held |

A decision names the digest of its command and no span. It is given to the row
whose command has that digest and whose span the decision's time is in. A
decision that fits no row, or more than one, is counted and given to none.

The holds of a row are made of its decisions, in the order of their times:

- A delayed start at `t` is a hold `delayed_start` from the end of the last
  stage of the row that ended by `t`, or from the row's start, to `t`. The
  scheduler records when it let the command go, not when it took hold of it.
- A kill and the retry after it are the two ends of a hold `stopped`. The run
  that the kill stopped is discarded: it is the run on the build machine
  (`Local.Execute` or `Local.WorkerExecute`) that the kill falls in, or that
  ended within a second before it. A command that is killed before it runs may
  still start a run: then every run that starts between the kill and the retry
  is discarded.
- A freeze and the unfreeze after it are the two ends of a hold `frozen`.
- A decision with no counterpart makes no hold: a stop with no start again
  before the row ends, a start again with no stop before it, a start while the
  command is stopped. No hold is taken to last to the end of the row. Such a
  decision is in `events` with `unpaired: true`, and a kill among them
  discards no run.

`args.stages` of a row with a hold has `memory_hold_us`, and
`discarded_run_us` where a run was discarded (`docs/stages.md`). No stretch of
the row is counted by two stages:

- A command is killed a moment before its run ends in the log. That moment is
  in the hold and in the discarded run, and is counted as the run's.
- Buck2 can race an action's attempt on another machine against its attempt on
  the build machine, and the scheduler acts on the local attempt alone. What a
  remote stage of the row (`Re.Queue`, `Re.Execute`, `Re.WorkerDownload`,
  `Re.WorkerUpload`) covers of a hold is counted as that stage's.
- A frozen command is held inside its run. That time is counted as the hold's,
  and is taken out of `execute_us`. No other hold takes time out of
  `execute_us`.

So `memory_hold_us` can be less than `held_us`. `daemon_us`, the residual, and
the `args.re.gap_*` keys are then of what neither a recorded stage nor a hold
covers; the three `gap_*` keys are absent where nothing is left, as in any row.

`run_end.args.guard` sums it up, and `--json` prints it as `trace.guard`:

| Key | Meaning |
|---|---|
| `version` | 1 |
| `readings` | readings of memory that the log has, which are no decision |
| `decisions` | decisions about commands |
| `unmatched` | decisions that were given to no row |
| `ambiguous` | those of `unmatched` that name a command that more than one row ran at that time, as an action built in several configurations does; absent where there is none |
| `unpaired` | decisions that were given to a row and made no hold |
| `other_command` | events that say they are of another command, which are not read; absent where there is none |
| `unknown` | events of a kind that is not known here; absent where there is none |
| `delayed_start`, `stopped`, `frozen` | how many rows have a hold of each kind |
| `actions`, `tests` | how many rows of actions, and of tests, have a hold |
| `held_us`, `frozen_us`, `discarded_us` | the sums of the rows' `held_us`, of the time they were frozen, and of their `discarded_us` |
| `peak_memory` | the highest reading of the memory charged to Buck2's control group, over the events of this command, in bytes. It is the daemon, everything it ran for any command, and file cache |
| `peak_memory_cache` | how much of `peak_memory` was file cache, which the kernel can drop, in bytes |
| `peak_memory_of` | how many readings `peak_memory` is the highest of: the events of this command. Readings with no decision are about ten seconds apart |
| `suspension` | `disabled` where the events say that the scheduler was switched off for the daemon: it then records what it reads and may stop no command. Absent otherwise |

A log with no event of the scheduler has no `guard` key, in `run_end` or in
any row. That is not the same as a log that says nothing was held: an older
Buck2, or a machine that the scheduler does not run on, records nothing. A log
with readings and no decision has the key, with every count at zero. A daemon
whose scheduler is switched off records readings too, and says so in each.

Buck2 sends each decision to every command that is running, under that
command's own ID. So the log of a command has the decisions about the actions
of another command of the same daemon: they name commands that the log has no
row for, and are counted in `unmatched`. So is a decision about a command with
no recorded end, which has no row: a log that is cut short has those.

The overview (`--stats`, `--json=overview` and the Overview window) has a
`Memory holds` row after the `Tests` rows wherever the scheduler decided
anything: how many commands were held back before they started, stopped to
start again or frozen, for how long in all, how much running was discarded,
what was not matched or not read, and the most memory that was charged to
Buck2 with how much of it was file cache. It says "test processes" where every
row with a hold is a test's, "actions" where every one is an action's, and
"commands" otherwise. Where the scheduler decided something and no decision
made a hold, it says how many times the scheduler decided, and does not say
that no command was held. A log with readings and no decision has no such row:
`trace.guard` has what was read. `--summary` prints a line for it after the
line for the tests, only where a command was held.

### The steps of the command itself

A command does work that is no action and no test: it waits for another
command to let go of the daemon, it syncs the file watcher, it sends files to
a device. The command profile keeps each such span in its list of what the
command did (`--json=command-profile`, `lifecycle`). A conversion also has a
row for each span of the kinds below that lasted a millisecond or more, beside
the rows of the actions and of the tests: `ph:"X"`, `cat:"command"`.

| Span | The row's name | `args.step` also has |
|---|---|---|
| `DiceBlockConcurrentCommand` | `waited for another command` | `other_command`: the ID of that command |
| `ExclusiveCommandWait`, where the log names the command that was waited for | `waited for another command (exclusive)` | `command_name`: the name of that command |
| `FileWatcher` | `file watcher sync` | |
| `ConnectToInstaller` | `install: connect to the installer` | `installer`: where the installer listens |
| `InstallEventInfo` | `install: send <artifact>` | `artifact`: the name of what was sent, and `path`: the file |
| `CreateOutputSymlinks` | `create output links` | |
| `SetupLocalResources` | `set up local resources for tests` | `target`: the test target they are for |
| `ReleaseLocalResources` | `release local resources` | |
| `BxlEnsureArtifacts` | `BXL: ensure artifacts` | |
| `CqueryUniverseBuild` | `build the query universe` | |

`args.step.what` is the kind of the span, as in the table, and
`args.step.cancelled` is `true` for a span that was cancelled. `args.src` is
`command_step`. A second row of one name has ` ~2` after the name, as the rows
of actions have. The event log calls the span of `SetupLocalResources`
`LocalResources`. An `InstallEventInfo` span is from Buck2's telling the
installer that a file is ready to the installer's answer: what the installer
does with the file before it answers, such as copying it to a device, is
within the span. A step has no stages, no command line and no digest. Every
command has an `ExclusiveCommandWait` span, in which it takes the daemon's
gate: that is a wait for another command, and has a row, only where the log
names the command.

The spans that only enclose others (`Command`, `CommandCritical`,
`DiceCriticalSection`, `DiceSynchronizeSection`, `DiceStateUpdate`,
`DiceCleanup`, `BxlExecution`) have no row. Neither have the phases (`Load`,
`Analysis`, `Materialization`, `FinalMaterialization` and the others), which
`--phases` draws.

A trace has rows for 2,000 steps at most. Of more, the longest have rows, so
that the timeline stays right about where the command's time went.
`run_end.args.steps` says how many rows there are (`rows`) and how many more
steps have none (`left_out`), and `--json` prints it as `trace.steps`. A
command with no such row has no such key. The rows are made from the command
profile's list, which is bounded too: a span that it did not keep
(`dropped_lifecycle`) has no row either. Where a step has no row, or may have
none, for either reason, the overview (`--stats`, `--json=overview` and the
Overview window) has a `Command steps` row that says so, with the counts. It
has none otherwise.

Steps are not actions. As with tests, every count and figure about actions is
what it is without them. The timeline does show them, in the lanes that the
actions and the tests leave free: once the tests have their lanes, each step,
in the order of their starts, is in the lowest lane that no action, no test
and no earlier step is in at any time from its start to its end. So a wait
before a build is in the first lane, before the build, and the steps of an
install follow the build in its lanes. As with tests, the row number of an
action counts the steps in lower lanes and earlier in its own lane, and
`trace.file_layout_lanes` counts the lanes that steps alone are in. The time
axis starts at the earliest bar and ends at the last, steps included. Steps
alone make no timeline: a command that ran no action and no test, such as a
query that waited for another command, is shown as its command profile, which
draws that wait among what the command did.

### One pass, with nothing written (`--no-cache`)

`--no-cache` reads an event log, or the log of a Command ID, straight into the
loaded build. It writes no conversion and no lock in the cache, and it neither
reads the cache nor adds to it. The rows are the rows a conversion writes, read
as a conversion reads them where it makes them, only never written out as text;
so `--json`, `--stats` and `--summary` print what they print from a conversion,
and refuse what they refuse. What may differ, and nothing else:

- What names the build. `trace.path` and `trace.graph.path` in `--json`, the
  first word of each `--summary` line that names the build and the `Trace
  file` row of the overview name the event log in place of the conversion
  file: by the path that was given, where one was; by the log's own path for
  `--last` and for a Command ID whose log is in the checkout; and by the
  Command ID where the log had to be downloaded.
- How long things took: `parse_ms` and `index_ms` in `health`, the load, stitch
  and chain times of `--summary`, and the lines that `--bench` adds, whose
  parse time is then the time to make and read the rows.
- What stderr says of the conversion. One line says that the log is read in one
  pass; the lines that say a log is being converted or reused, and the line
  that names the record of what each action ran, are not printed.
- The record of what each action ran is not made, so the rows do not point into
  one. Nothing that `--json`, `--stats` or `--summary` prints is read from it.
- What `--max-input-bytes` is held against: the event log, and nothing else.
  The rows are never text, so they have no size to hold to the limit. A log
  under the limit is read here even where a conversion of it writes rows over
  the limit, which is refused. The dependency graph is of any size both ways:
  a conversion keeps it as tables, not as text.

A dependency graph that cannot be used is left out with the warning of the
converting way (`ignoring the dependency graph: ...`): the graph goes
through the same checks, and says the same.

`trace.capture` is the stamp a conversion of the same log with the same options
carries.

A log that has to be downloaded goes to a directory of this process's own under
the system's temporary directory, which is removed once the log is read, or once
reading it failed. A retrace that is killed removes nothing: its directory, with
what was downloaded so far, stays until the next `--no-cache` run that downloads
a log, which removes every such directory of the same user that no living
retrace holds.

It is refused, with exit code 2 and before anything is read:

- with a conversion, which is read as it is;
- with no `--json`, `--stats` or `--summary`: the window opens converted files;
- with `--out=`, which names where files go, and with `retrace ingest`, which
  writes files;
- with `--action=action:N`: one pass keeps the whole row of one action, found
  by its exact name, and `action:N` is a row number in a converted trace.
  `--action=<exact name>` works. A name that several actions share is refused
  as it is from converted files, and telling them apart then needs a
  conversion.

The parsed trace retains its source file handle. Later extras/detail
reads use that same generation and independent read positions, not a
fresh open of a mutable path. Atomic replacement therefore leaves an
existing reader on its original file; conservative metadata validation can
require reopening even after replacement. Detected in-place changes refuse
subsequent reads. Producer completeness does not excuse dropped trace
rows or unfinished run records: artifact health is checked independently.

## Exit codes

- `0` — a result was emitted. A failed *build* in the capture is data
  (it appears in `Result`/`failed` fields), not a tool failure. A build
  whose outcome the log does not record is reported as unknown, never
  as success.
- `2` — refusal or usage error, with the reason on stderr: unreadable
  or over-cap input, an unsupported-encoding or corrupt graph, an
  ambiguous or unknown `--run`, an unknown `--json` topic. An ingest
  validation refusal publishes no new trace, graph or execution store; existing
  final artifacts remain intact. Publication I/O failures have the narrower
  guarantees described above.
- `retrace ctl`, which asks a window that a program can drive, has two more:
  `1` when what was asked was not done, and `3` when it was done and the window
  refused something on the way. What was not done is said on stdout, on a line
  that starts with `not done:`, whether the window did not do it or
  `retrace ctl` found no window to ask.
  [Driving the window from a program](driving.md) says what a window refuses.

## Accounting rules

- The command profile and the action dependency model are separate surfaces.
  `command-profile` exports the selected run's recorded lifecycle intervals,
  Buck critical-path entries and daemon counter samples without combining their
  different clocks or scopes. Native traces carry this as `ph:"M"`,
  `cat:"command-profile"`, `name:"command_profile"`, with
  `args:{run,profile}`; `profile.schema_version` is currently `1`. The run ID
  binds the profile to its selected invocation. A reported model duration is
  not an observed interval. Recorded model offsets may use an approximate
  alignment to the daemon Command start, marked `approximate_alignment`; no
  alignment error bound is recorded. Without that anchor, model offsets remain
  unaligned. A duration cannot supply a missing timestamp. Missing profiles are
  explicitly refused with null data, never synthesized from the
  action timeline. Rejected/dropped evidence and producer qualifications remain
  visible in the typed profile and its limitations.
- **Action model CP** uses recorded action dependencies and durations, not the
  temporal proximity of actions. Serial Chain and its network Levers estimates
  are no longer interfaces; the action-DAG what-if scenarios remain conditional
  model calculations. Time outside the first-to-last action window is reported
  without assigning an unrecorded cause such as startup, loading or analysis.
- Dangling references (a dep whose producer is absent from the log, a
  join token no definition names) are *counted*, reported in coverage,
  and gate the result to `partial` — they are never both dropped and
  uncounted.
- Graph lines that are not JSON are counted. A torn tail (the last
  lines of a killed build) is told apart from malformed lines inside
  the file, and only a torn tail relaxes the undefined-reference
  refusal. A line that is JSON but of the wrong shape is a bad row,
  counted separately, and a rejected line leaves no name behind that a
  trace action could match.
- Denominators come from the input's own declarations (the graph
  header's coverage block, the trace's row count), not from what the
  loader happened to keep. Declared-versus-observed disagreements —
  header nodes and edges against rows loaded, footer counts against
  records recorded — are counted, reported in coverage and gate the
  result to `partial`. An absent declaration is reported as unknown,
  never assumed satisfied.
- Coverage scopes are separate for actions with a defining graph row
  (`actions-with-graph-nodes`), for declared rows and edges, and for
  the capture's declared counts. An action whose name appears only as
  another row's dependency is not covered: its defining row is
  missing.
- Zero-weight structural rows (transitive-set join nodes) never enter
  work/time denominators; they carry connectivity, not cost.

## What kind an action is

An action is of one kind: `object`, `library`, `binary`, `generated`, `script` or
`other`. The kind is the `type` of the action in `--json`, the Type column of the
tables, what the Category row of the action's detail says after the category
(`rustc — object`), and the class that colours the action's bar on the timeline.
One rule gives all four, so they agree.

Buck2's category of the action (`args.src`) decides, by the first of these lines
that fits it:

| A category that | is |
|---|---|
| is `genrule`, `download_file`, `cas_artifact` or `http_archive`, or starts with `genrule_` (what a genrule makes, and what Buck2 fetches) | `generated` |
| is `write`, `write_json`, `write_macros_to_file`, `write_hmap`, `copy`, `symlinked_dir` or `assembled_dir` (what Buck2 does itself, with no command) | `script` |
| is `rustc`, `javac_and_jar`, `pre_dex`, `semanticdbkotlinc` or `ocaml_complete_obj_link`; is `kotlinc`, `javacd_jar` or `kotlincd_jar`, or ends with an underscore and one of them; is `thin_lto_opt_object` or `thin_lto_opt_archive`, or starts with one of them and an underscore | `object` |
| is `generate_shared_library_interface`, `strip_shared_lib`, `cxx_link` or `apple_metallib_link` | `library` |
| is `strip_executable` | `binary` |
| is `cxx_compilation_database`, `filter_modules_precompile_argsfile` or `cuda_compile_prepare` (what is written down for a compile, and compiles nothing) | `other` |
| is a link: it is `link`, or has the word `link` after an underscore (as `cxx_link_executable` and `go_link` have) | `library` where the category has the word `shared`, `link_group`, `stub_library`, `interface`, `omnibus`, `dynamic_thunk` or `native_extension`, or the action's name has `.so`, `.dylib` or `.dll` at its end or before a space, a closing bracket or a version (a dot and a digit, as in `libx.so.1`), or has `.framework/` in it; `binary` otherwise |
| has `archive` in it | `library` |
| has `compile` in it | `object` |
| is anything else | `other` |

What a row says in brackets is an example or an explanation, and no part of the rule.

The words of the rule are words: each has an underscore or an end of the category on
either side of it. So `cxx_link_rust_shared` says that it links a shared library, and a
category that has the letters of `shared` inside a longer word does not. A category
that has the word `link` only at its start is no link: `link_groups_extract_syms`
lists symbols. Nor is one that has the letters of `link` and not the word:
`symlinked_dir` is in the table, and `static_archive_linker` makes an archive. A plain
`cxx_link` makes a shared library: the link of an executable says what it links, as
`cxx_link_executable` does.

But for the file of a shared library in a link, the words of an action's name do not
count: a name holds a target and a file, which say nothing of what the action does.
Only a row with no category at all goes by its name.

Two classes of the timeline are not kinds. The bar of an action that a cache served
is `cache`, whatever the action builds and whichever cache it was: the action cache,
the local one, a dep file, or remote execution's own. These are the actions that are
counted as cache hits. The bar of a test is `test`.

## Build outcome and capture completeness are independent

`run_end.outcome` (`success`, `failed` or `unknown`; `exit` is null
when unknown) records what the log says about the build. A log with
neither the client's command result nor the command end (a build that
was killed, a torn capture, a build still running) is unknown, and
every reader of the outcome, the overview row included, says so
rather than defaulting to success.

`run_end.dep_capture` and the graph header's `coverage.dep_capture`
carry the same object and record whether the dependency capture is
whole: whether it was enabled at all (`not-enabled` is not a gap),
whether the footer is present and explicitly final, its declared counts
against what the reader recorded, and whether the log decoded to its
end. The two are independent: a failed build can have a complete
capture, and a successful build an incomplete one. A capture that falls
short warns in `health` with each shortfall named; an absent declaration
is reported as unknown, never taken as satisfied.

## Topic naming

`--json` topic names are hyphenated on the command line (`cp-rank`,
`re-queue`, `critical-path`); the emitted JSON object keys are the
same names with underscores (`cp_rank`, `re_queue`, `critical_path`).
One name, two spellings, mechanical mapping — tooling that joins on
keys should expect the underscored form.

## The execution-admission band

Rung-2 instrumented captures carry, per remote action in `args.re`:
`submit_us` (the submit interval: from asking for an
execution slot until RE accepts the stream), `rs_exec_sem_wait_us`
(parked on buck2's execution_concurrency_limit — the dominant
component), `rs_rpc_open_us`, `rs_request_prep_us`, and
`rs_exec_sem_permits_available` (slots free when the action queued).
The submit interval covers the permit wait, then request preparation,
then opening the stream. The unexplained remainder subtracts permit
wait, RPC open, and preparation. The submit total mixes
waiting and work; only `rs_exec_sem_wait_us` measures execution-slot
queueing. These are parallel-lane times — do not read their
totals as wall. An absent measurement is not a measured zero. The
`free-admission` config what-if (`--simulate-config=free-admission`,
and the CP walker's toggle) subtracts only valid recorded
`rs_exec_sem_wait_us`, preserves recorded current execution, and replays.
The stream open and request preparation remain; the result is a
conditional model change, not a capacity-change prediction.

## Stacked what-if overrides

Per-action overrides in the CP walker are applied on top of the
whole-graph free-admission transform and win for the nodes they edit.
A row's savings cell is its marginal: the simulated critical path with
only that row reverted to the base the rest of the scenario stands on
(the admission-free weight when that toggle is on, the measured one
otherwise), minus the scenario's critical path. Marginals are signed. Zero means
reverting this row alone does not lengthen the scenario's critical path; it is not
a statement about path membership. Marginals do not add up because changes can
expose shared or alternative critical paths.

The cache-hit replay replaces a step's duration with its own recorded
`stages.cache_query_us`. It is lookup only (the restore a hit would
also pay is not captured by native ingest) and it is refused when the
record has no such key; a recorded zero is a measurement and is
offered.

## Transfer pricing

Bandwidth what-ifs are hypothetical bytes/rate replacements, not measured
network bandwidth or predictions of a faster link. Input preparation uses
logical input bytes, including files that may be cache-resident. Output upload
uses logical output bytes; neither size is measured traffic.

The client input-upload leg uses the recorded batch size
(`args.re.iu_bytes_uploaded`, nominal, before retries), or declared input size
(`args.bytes_in`) as an explicit proxy when that size was not recorded. When
the CAS-call duration was recorded, only that part of the upload interval is
replaced; otherwise the whole upload band is modeled. That replacement does
not prove all CAS-call time was network service. A measured zero call duration
or zero-byte batch leaves this leg unchanged. Invalid call durations or batch
sizes disable the leg rather than selecting a fallback. Other valid legs
remain usable, and the replay preserves recorded current execution.

Each scenario reports measurement coverage and its assumptions. Missing bytes,
partial timing, and overlapping counters limit the interpretation; elapsed-time
residuals are not silently assigned to storage.

Retrace does not infer daemon backlog or pipeline service rates. Recorded
residuals and positioned gaps do not prove post-worker queueing or a
service-rate ceiling.

## Retry fates

`--json=retries` classifies every discarded attempt by FATE against
the attempt that won: `concurrent` (its interval overlaps the winner;
the causal delay effect is not established), `rerun` (ended before the
winner started) or `unknown` (the
capture gives no interval retrace can compare). There is no
infrastructure-vs-user split: an earlier `infra_churn` count
classified by status STRING, and every status ("Cancelled" included)
turned out to carry both fates.

How a fate was decided travels beside it as `fate_basis`. The
interval relation is exact (`client-interval`) when both the discarded
attempt and the winner carry `client_start` and positive matching command
durations, within the containing action: a buck2 whose command
records include `client_attempt.start_time` writes each attempt's start on the
buck2 host's clock, and that start with the attempt's wall time is one
interval on one clock. The winner's duration is `args.winner.dur_us`,
not the action's total `wall_time_us`. Without comparable starts, an attempt is `concurrent` only
when its duration and the winner's cannot both fit inside the action's
span (`duration-overflow`); anything else is `unknown`. A missing
winner duration or a zero-length attempt (a record buck2 wrote without
measuring the attempt) is `unknown`, never a zero-length winner placed
at the action's end. The exact rule assumes the host's clock did not
step between the two attempts; retrace does not detect steps. Captures
made before the field existed show mostly `concurrent` and `unknown`.

`lost_us` is the discarded attempts' command elapsed time as buck2
measured each, which can include client queueing and download; it is
not worker occupancy. `unknown` attempts count in `lost_us` and never
in `delay_us`. The census carries the coverage pairs
`discarded-attempts-with-known-fate` and
`discarded-attempts-with-exact-interval`, and is `partial` when any
attempt is unclassified or count-only. `delay_us` is the rerun share's
summed pre-winner elapsed budget, not measured critical-path impact or
a bound on contention from concurrent/unknown attempts.

A retry finding with classified attempts and a usable graph reports
`estimate: "cp-replay"`: the captured critical path minus the replayed
critical path after subtracting each action's classified pre-winner
budget from its duration, floored at zero, with other costs and edges
fixed. This is a conditional scenario, not measured savings or a causal
bound on the benefit of eliminating retries. Unknown and count-only
attempts are outside that scenario; when no attempts are classified,
or no graph replay is available, `opportunity_us` is absent and
`estimate` is `"none"`. A concurrent-only scenario can report zero
because it removes no pre-winner budget; that does not establish zero
contention or zero build impact.

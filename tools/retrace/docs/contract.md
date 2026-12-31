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
not a resident set size. The figure is of one command. File pages that several
commands share are charged to the one that touched them first, so the figures
of several commands are never added up: a sum is not the memory in use at any
moment. The overview's `Tests` row says the largest figure of the test
processes and the middle one, which half of the processes, or one more, reach.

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
| `local_queue_us` | the sum of the time that the processes waited for a slot on the build machine: the `local_queue_us` of the stages of their rows (`docs/stages.md`); absent where none waited |
| `session`, `session_id`, `exit` | the test session, and the test runner's exit code |

`start_us`, `end_us`, `process_start_us`, `process_end_us`, `ran_start_us` and
`ran_end_us` are instants: microseconds since the epoch, as a row's `ts` is.
`case_us`, `process_us` and `local_queue_us` are lengths, in microseconds.

A process's command executes for as long as the executor's stages under its
span say (`Local.Execute`, `Local.WorkerExecute`, `Re.Execute`), which is
shorter than its row: the row starts with the wait for a slot and for the
inputs. A command that was killed and run again executed twice, and both
times count in `at_once` and `process_us`. A log with no such stage has no
`ran_start_us`, `ran_end_us`, `at_once` or `process_us`, and any other time or
name is absent where the log does not have it.

Tests are not actions. The counts of actions, of failures and of cache hits,
the cache figures, the dependency graph, the action model's critical path, the
tables of what is worked out from actions and the in-flight chart are what they
are without the tests.

Two tables rank the rows of a command, and have its tests beside its actions:
**Top memory** (`--json=top-memory`), by peak memory, and **What took longest**
(`--json=longest`), by how long each took, which has the rows of the command's
own work too (below). In `--json` the row of an action is what it is without
the tests, key for key, and its `type` is the kind of thing that it built. The
row of a test, or of the command's own work, has no `type`. It has `what`,
which no row of an action has: `test`, `test listing` or `step`. In the window
the Type column of the two tables says the kind of thing that an action built,
and `test`, `test listing` or `command` of a row that is no action.

Each kind is ranked by itself. The bar of a test is as long as its waits and
its holds make it, and a test process is charged the file cache that it reads,
so the tests of a command, ranked with its actions, would leave none of the
actions in a short table. A table has the first N actions, the first N tests
(test processes and test listings together) and, in the list of what took
longest, the first N parts of the command's own work, together in the order of
the figure; of two rows with one figure, an action is first. N is 10 for Top
memory, in the window and in `--json=top-memory`, whatever `--topk` says. For
the list of what took longest it is 60 in the window and `--topk` in
`--json=longest`.

Where the list of what took longest does not have every action, because the
command ran more than N, a part of the command's own work is in it only where
it took at least as long as the shortest action that is. A sync of the file
watcher that took a millisecond is not among what took longest in a build.

Where a table has a row that is no action, `coverage` says how many rows of
each kind the table has, of how many were ranked: `actions-shown`,
`tests-shown`, `steps-shown`, which is 0 of some where every part of the
command's own work took less than the shortest action in the list. A table of
actions alone is the table that it always was, one list cut at N, with no such
counts: the list of what took longest of a plain build is that, whatever its
command did of its own.

The peak memory of a test is the most memory that was charged to that one
process, including file cache that it was the first to read, so the figures of
several are not to be added up. The window says so above the Top memory table
where a row is a test's, `top_memory.limitations` says so, and so does the
overview's `Tests` row beside its figures.

`top_memory.coverage` says how many of the tests have a figure
(`tests-with-maxrss`) beside how many of the actions do. A command that ran no
action has Top memory where it has tests, and the list of what took longest
where it has tests or rows of its own work. `--json=action-detail
--action=<name>` finds a test, or a row of the command's own work, by its exact
name as it finds an action, and its `data` then has `what` too. The breakdown
by type has no row for tests: its shares are of the work of the actions.

The timeline does show the tests, in its first lanes, where they are seen. Each
test, in the order of their starts, is in the lowest lane that no row of the
command's own work (below) and no earlier test is in at any time from its start
to its end. The actions are then packed around the tests and the command's own
work: each action, in the order of their starts, is in the lowest lane that no
earlier action is in as it starts, and that no test and no row of the command's
own work is in at any time from its start to its end.

- Where no test and no row of the command's own work is there at any time from
  the start of the first action to the end of the last, every action has the
  lane that it has without them, and a lane reads from the build to the tests
  that follow it. Tests mostly follow the build.
- Otherwise any action can be in another lane than it has without them, further
  down or further up. An action that is kept out of a lane leaves that lane to
  the others, so one that meets no test and no row of the command's own work
  can move too. The actions can then be in more lanes than the most of them
  that were there at one time.
- A command with no test and no row of its own work is laid out as if there
  were no such thing.

The count at the end of the first line of `--summary` (`… | 9227 lanes`) is
the most actions that were there at one time: the lanes that the actions take
with nothing else in their way. It is a figure of the build, and the same
whatever tests and work of its own the command has. An action is there from
its start to its end, and for a microsecond where it has no length, and one
that ends as another starts is not there with it. The window says that figure
on the line above the lanes (`in flight — up to 5,471 here; 9,227 at most at
one time in the whole command · lanes 0–70 of 9,231`). How many lanes the
timeline has, with the tests and the command's own work in them, is on the same
line, after `of`, and in the corner of the overview (`9,231 lanes`). The first
figure of the line is of the part of the timeline in view. The timeline is cut
into short stretches, and each counts every action that is there at any time of
it: so it is a limit, the most that can have been in flight there, and no more
than were ever there at one time.

The rows of a trace are kept lane by lane, so the row number of an action
(`action_index`, `--action=action:N`) counts the tests in lower lanes and
earlier in its own lane, and `trace.file_layout_lanes` counts the lanes that
tests alone are in.

The time axis of the timeline is the command, from its start to its end. Zero
on it is the command's start (`run_start`), and it ends where the command does
(`run_end`), or at the end of the last bar where the trace has no end of the
run or a bar outlasts it. The start is the start time in the header of the
log. A log from before Buck2 wrote that time has none: its command then starts
with the first event of the log, the first thing that the log has, and
`run_start` has that time. The offsets of the command profile are from it too.

The time before the first bar and after the last is blank: it is the part of
the command's time that no bar accounts for. Every time that the window gives
is on that one clock: the ruler, the note at the pointer, the `Started` and
`Memory hold` rows of a detail, the overview, and what `retrace ctl` says and
takes. Away from the ruler a moment is said in words (`49.8s into the
command`), and a length as a length (`7.8s into its run`, `20.2s later`). Only
the chronology of a detail counts from the start of its bar, with a `+` before
each time, and says so above its chart.

Any other trace is on the clock of its bars, from the earliest bar to the end
of the last: a trace with no `run_start`, one with several runs, and one with a
bar that starts before its run does. A `run_start` at the first of all times,
or before it, is no start: a trace made by hand can have one, and a log with no
start time in its header was once converted so. The note at the pointer and
the `Started` row of a detail then say what they tell a start from: the first
bar where the trace does not say when its command started
("6.80s after the first bar"), the selected run where there are several
(`+6.80s from selected run origin`), and the command where a bar starts before
it ("5.00s before the command"), though the ruler does not start with the
command there. `retrace ctl select` then says both: where the bar starts on the
ruler, which is what `show` takes, and when it started, in the words of the
note at the pointer. `--json` gives times as they are in the log, and gives the
same ones whichever clock the timeline is on.

A test process whose command failed, or of which a test case failed, is drawn
as a failed action is. A step of the critical path that Buck reports opens a
test only where the step names that test's span: none is matched by its time or
by its name.

`--json` prints `run_end.args.tests` as `trace.tests`. For a command that ran
actions, the overview (`--stats`, `--json=overview` and the Overview window)
has a `Tests` row after `Actions run`, and a `Test session` row where the log
names the session.

The window draws the session as a link to press where the log names it by the
address of a page: in that row, and in the `stdout` and `stderr` tabs of a
test's detail. Nothing else that a log says is a link: no other row of the
overview, whatever its value. A log is input that anyone can write, and the
system opens a text that is no address as a file of that name, so a text is
taken for an address only where a parser of addresses reads it as the very text
that is written, and a press opens what is shown, to the letter:

- every character is a printing ASCII character;
- it starts with `http://` or `https://`, in small letters;
- then a host that is a name: labels of small letters, digits and hyphens with
  a dot between two, each starting and ending with a letter or a digit, none
  starting with `xn--`, and the last one starting with a letter. No user name,
  no number and nothing in brackets;
- then, if any, a colon and a port: a number up to 65535 with no zero before
  it, and not the port that the scheme has anyway;
- then a path that starts with `/` and has no `.` or `..` segment, and after
  it, if any, a query after `?` and one fragment after `#`: letters, digits,
  `-._~!$&()*+,;=:@/` and `%` before two hexadecimal digits.

Any other text is plain text, among them some true addresses (one with no
path, one whose host is a number).

The `Tests` row says how long the processes waited for a
local slot, where they waited more than a second in all. The overview's `Total
time` row also says how long it was from the first start of a test to the last
end of one, and its `Result` row how many test cases failed (`fail`, `fatal`
or `timeout`).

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
Under pressure it holds back a command that is about to start, and it freezes
a command that is running, or kills it and runs it again later. Its event log
records each such decision as an instant, and a reading of memory now and
then. A conversion keeps the decisions in the rows of the commands they are
about, an action's or a test's, as `args.guard`:

| Key | Meaning |
|---|---|
| `version` | 1 |
| `holds` | `[what, offset_us, duration_us]` for each stretch for which the command was held, in time order: the first 1,000 of them; `what` is `delayed_start`, `killed` (killed, to be run again) or `frozen` |
| `discarded` | `[offset_us, duration_us]` for each run of the command that was killed and run again: the first 1,000 of them; absent where there is none |
| `events` | the decisions about the command, in time order: the first 1,000 of them |
| `more` | what the row does not keep one by one, where the command has more than 1,000 of any of the three: `events`, how many more decisions; `holds` and `holds_us`, how many more holds and the sum of their lengths; `discarded` and `discarded_us`, the same of the discarded runs; `from_us`, the offset of the first hold or discarded run that the row does not keep. Each is absent where there is none, and so is `more` |
| `held_us` | how long the command was held: all of its holds, clipped to the row, with no stretch counted twice |
| `discarded_us` | what all of its discarded runs lasted, together |
| `unpaired` | how many of the decisions made no hold; absent where every one did |

An offset is from the row's `ts`. Each of `events` has:

| Key | Meaning |
|---|---|
| `kind` | Buck2's name for the decision, in lower case: `wake_delayed_start`, `suspend_kill`, `wake_retry`, `suspend_freeze` or `wake_unfreeze` |
| `offset_us` | the time that the scheduler gives the decision, not the time at which the log took it in. That later time stands for it only where the event gives none |
| `unpaired` | `true` for a decision that made no hold; absent otherwise |
| `run_offset_us`, `ran_us` | for a kill: when the run that it ended started, and how long that run lasted, where the row has that run. A command takes time to die, so the run can end after the kill. Where the command was killed before it ran, the run starts after the kill |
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
- A kill and the retry after it are the two ends of a hold `killed`. The run
  that the kill ended is discarded: it is the run on the build machine
  (`Local.Execute` or `Local.WorkerExecute`) that the kill falls in, or that
  ended within a second before it. A command that is killed before it runs may
  still start a run: then every run that starts between the kill and the retry
  is discarded. None is where the retry has no time of its own: the time at
  which the log took it in is later, and the run that counted may have started
  by then.
- A freeze and the unfreeze after it are the two ends of a hold `frozen`.
- A decision with no counterpart makes no hold: a kill or a freeze with no
  start again before the row ends, a start again with neither before it, a
  start while the command is killed or frozen. No hold is taken to last to the
  end of the row. Such a decision is in `events` with `unpaired: true`, and a
  kill among them discards no run.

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
- What a hold covers of a wait for a local slot is counted as the hold's, and
  is no part of `local_queue_us`.

So `memory_hold_us` can be less than `held_us`. `daemon_us`, the residual, and
the `args.re.gap_*` keys are then of what neither a recorded stage nor a hold
covers; the three `gap_*` keys are absent where nothing is left, as in any row.

A command that Buck2 kills and runs again without end would make a row too
large to be read back, so a row keeps the first 1,000 of its decisions, of its
holds and of its discarded runs, and counts the rest in `more`. For the same
reason `args.activity.spans` has the first 16,384 states of a row, which is as
many as a reader takes, and `rejected` counts the rest. `held_us`,
`discarded_us` and every figure of `args.stages` are of the whole row all the
same. A reader knows nothing of such a row from `more.from_us` on: the window
draws its bar as far as that, lists no state after it, and says so where the
pointer is over the bar and in the list of what the row recorded. The note at
the pointer says what the command has more of than the row keeps: holds,
discarded runs, or both. A row that keeps every hold and every discarded run
and not every state is drawn in full as far as its last state starts, and the
note says that.

`run_end.args.guard` sums it up, and `--json` prints it as `trace.guard`:

| Key | Meaning |
|---|---|
| `version` | 1 |
| `readings` | events of the scheduler that are a reading of memory and no decision |
| `decisions` | decisions about commands |
| `unmatched` | decisions that were given to no row |
| `ambiguous` | those of `unmatched` that name a command that more than one row ran at that time, as an action built in several configurations does; absent where there is none |
| `unpaired` | decisions that were given to a row and made no hold |
| `other_command` | events that say they are of another command, which are not read; absent where there is none |
| `unknown` | events of a kind that is not known here; absent where there is none |
| `delayed_start`, `killed`, `frozen` | how many rows have a hold of each kind |
| `actions`, `tests` | how many rows of actions, and of tests, have a hold |
| `held_us`, `frozen_us`, `discarded_us` | the sums of the rows' `held_us`, of the time they were frozen, and of their `discarded_us` |
| `peak_memory` | the most memory charged to Buck2's control group that an event of this command says, in bytes. It is the daemon, everything it ran for any command, and file cache |
| `peak_memory_cache` | how much of `peak_memory` was file cache, which the kernel can drop, in bytes |
| `peak_memory_of` | how many events `peak_memory` is the highest of: every event of this command, a decision or a reading, says how much memory was in use. Readings are about ten seconds apart |
| `suspension` | `disabled` where the events say that the scheduler was switched off for the daemon: it then records what it reads and may kill or freeze no command. Absent otherwise |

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
anything: how many commands were held back before they started, killed to
be run again or frozen, for how long in all, how much running was discarded,
what was not matched or not read, and the most memory that was charged to
Buck2 with how much of it was file cache. It says "test processes" where every
row with a hold is a test's, "actions" where every one is an action's, and
"commands" otherwise. Where the scheduler decided something and no decision
made a hold, it says how many times the scheduler decided, and does not say
that no command was held. A log with readings and no decision has no such row:
`trace.guard` has what was read. `--summary` prints a line for it after the
line for the tests, only where a command was held.

### The command's own work

A command does work that is no action and no test: it waits for another command
to let go of the daemon, it syncs the file watcher, it takes the file changes
into its graph, it sends files to a device. The command profile keeps each such
span in its list of what the command did (`--json=command-profile`,
`lifecycle`). A conversion also has a row for each span of the kinds below that
lasted a millisecond or more, beside the rows of the actions and of the tests:
`ph:"X"`, `cat:"command"`. The window calls these rows the command's own work.
Their bars are of a class of their own, `command`, with its own colour
(`[colors.class]`) and its chip in the legend, so that they do not look like
actions. The keys of `--json` call such a row a step (`args.step`,
`trace.steps`, `what: "step"`): the window keeps that word for a step of the
critical path.

| Span | The row's name | `args.step` also has |
|---|---|---|
| `DiceBlockConcurrentCommand` | `waited for another command` | `other_command`: the ID of that command |
| `ExclusiveCommandWait`, where the log names the command that was waited for | `waited for another command (exclusive)` | `command_name`: the name of that command |
| `DiceCleanup` | `wait for the last command's work to stop` | |
| `FileWatcher` | `file watcher sync` | |
| `DiceStateUpdate` | `apply file changes to buck2's build graph` | |
| `ConnectToInstaller` | `install: connect to the installer` | `installer`: where the installer listens |
| `InstallEventInfo` | `install: send <artifact>` | `artifact`: the name of what was sent, and `path`: where the file is. Either can have a space in it |
| `CreateOutputSymlinks` | `create output links` | |
| `SetupLocalResources` | `set up local resources for tests` | `target`: the target that provides the resource, set up once for the tests that need it |
| `ReleaseLocalResources` | `release local resources` | |
| `BxlExecution` | `BXL: run the script` | `function`: the name of the script's function, which is what the log has of the script. The detail calls it `Script function` |
| `BxlEnsureArtifacts` | `BXL: build and fetch what the script asked for` | |
| `CqueryUniverseBuild` | `build the query universe` | |

`args.step.what` is the kind of the span, as in the table, and
`args.step.cancelled` is `true` for a span that was cancelled. `args.src` is
`command_step`. A second row of one name has ` ~2` after the name, as the rows
of actions have. The event log calls the span of `SetupLocalResources`
`LocalResources`. An `InstallEventInfo` span is from Buck2's telling the
installer that a file is ready to the installer's answer: what the installer
does with the file before it answers, such as copying it to a device, is within
the span. A `BxlEnsureArtifacts` span is around the building of what the script
asked for: the actions of that building have rows of their own at the same
time, so its time is not time beside theirs. Such a row has no stages, no
command line and no digest. Its detail says `the command's own work, not an
action` where an action's says its category, and has no row for a target: the
kind of the span is in `--json` alone. The `Build timeline` popup and the
command profile call a span of these kinds by the name of its row, wherever
they name it: the row of the chart, the note at the pointer, the list of what
is recorded and the heading of what is selected. Every command has an
`ExclusiveCommandWait` span, in which it checks that no command that must run
alone is running; a command that must itself run alone, as `buck2 explain`
must, waits there for the others to end. That span is a wait for another
command, and has a row, only where the log names the command. Where it names
none, the popup and the profile call it `check that no command that must run
alone is running`.

The spans that enclose the work of others (`Command`, `CommandCritical`,
`DiceCriticalSection`, `DiceSynchronizeSection`) have no row. Neither have the
phases (`Load`, `Analysis`, `Materialization`, `FinalMaterialization` and the
others), which `--phases` draws.

A trace has rows for 2,000 such spans at most. Of more, the longest have rows,
so that the timeline stays right about where the command's time went.
`run_end.args.steps` says how many rows there are (`rows`) and how many more
spans have none (`left_out`), and `--json` prints it as `trace.steps`. A
command with no such row has no such key. The rows are made from the command
profile's list, which is bounded too: it keeps the first 4,096 spans to end, so
a span that ends after those (`dropped_lifecycle`) has no row, however long it
is. A long wait can be the one that is left out. A span that had not ended as
the log ended has no row either: that is the log of a command that hung or was
killed. Nor has one whose end has no usable length. The command profile counts
the spans of the kinds above that have no row for these two reasons
(`own_work_open_at_eof`, `own_work_rejected`). Where a part of the command's
own work has no row, or may have none, for any of these reasons, the overview
(`--stats`, `--json=overview` and the Overview window) has a `Command's own
work` row that says so, with the counts. It has none otherwise.

The command's own work is no action. As with tests, every count and figure
about actions is what it is without it, but for the lanes that the actions are
in. The timeline does show it, in its first lanes: its rows are placed before
the tests and the actions, each, in the order of their starts, in the lowest
lane that no earlier such row is in as it starts. So a wait before a build is
in the first lane, before the build, and a row that is there while the build is
has a lane at the top, with the actions around it. As with tests, the row
number of an action counts such rows in lower lanes and earlier in its own
lane, and `trace.file_layout_lanes` counts the lanes that they alone are in.
Such a row lengthens nothing: the time axis is the command's. The command's own
work alone makes no timeline: a command that ran no action and no test, such as
a query that waited for another command, is shown as its command profile, which
draws that wait among what the command did. The list of what took longest
(`--json=longest`) has these rows beside the actions and the tests.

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

Three classes of the timeline are not kinds. The bar of an action that a cache served
is `cache`, whatever the action builds and whichever cache it was: the action cache,
the local one, a dep file, or remote execution's own. These are the actions that are
counted as cache hits. The bar of a test is `test`, and the bar of a part of the
command's own work is `command`: neither is an action, whatever its row says. The two
tables that have such rows beside the actions say `test`, `test listing` or `command`
in their Type column, where they say an action's kind.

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

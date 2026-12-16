# retrace — buck2 build-trace explorer

Timeline GUI and headless analyses for buck2 builds, over the action
trace and real dependency graph captured by the event-log dependency
recorder (`buck2 build --log-action-graph`, `buck2 log graph`).

New to retrace? Start with [Getting started](docs/getting-started.md). In the
window, the **Help** menu has that page, this manual and the reference documents.

`--json=cp-rank` ranks conditional action-removal savings (share-of-CP is not
savings: elimination only helps until the shadow path binds), and
`--simulate=NAME|node:N [--scale=F]` replays one action's what-if. An exact name
wins; otherwise a unique substring is accepted. Ambiguous names are refused;
`node:N` selects an action node from the currently loaded graph. The report
prints the new simulated CP and path.
`--simulate-config=free-admission` replays the build with every
execution-admission wait removed. In the GUI, right-click a CP-walker
strip bar or table row to simulate that step at 75/50/25%, removed, or
as a cache hit (lookup only; offered when the step recorded a
cache-lookup time); the walker's Savings column ranks steps by true CP
sensitivity. The bar under the walker's table shows what the path's stage
counters add up to. The wheel zooms it and a drag pans it, as on the strip; a
piece shows its name once it is wide enough to hold it. Pointing at a piece shows
its box: what the stage is, in a sentence; its time by where the path's steps
ran, on RE workers, on the build machine by its name, or nowhere for a cache hit
and for a file Buck2 wrote itself; what those steps recorded beside the time, CPU
time for execution and sizes for the transfers; and the step that spent the
longest in it. Time that the build machine timed itself is on its line, also for
a step that ended as a cache hit after an attempt there. A number that only some
of a line's steps recorded says how many did: the log has CPU time only for a
command that ran on a remote worker. A dash stands for a number that is left out
on purpose: a cache hit's record gives the size of its inputs, but nothing ran
that needed them. A piece of an action's own stage bar shows the same box. The
wheel zooms that bar too, a drag pans it and a double-click fits it again, so
that a stage too short to see can be read. Who measured each stage is in
**Help → Stage glossary**.

`docs/contract.md` holds the honesty rules every emitted number follows,
and `docs/stages.md`
defines the stage counters and names who measured each one.
They may overlap; they are not a partition of wall time.

Action details lead with target, category, start and wall time, followed by
optional **Chronological activity** and the always-visible allocation bar.
**Stages** opens from its disclosure or a click on that bar; chronology is an
independent disclosure above the stage totals. Remote states
and local work share one elapsed-time axis, including recorded cancellations
and overlapping fallback. Execution follows with **Command / stdout / stderr**
tabs, bounded searchable previews and explicit Copy/Save actions. Recorded
command reports remain separate from observed command starts. Missing commands
can be looked up as metadata without downloading their input tree; remote
lookups are always explicit. [Commands and output](docs/execution.md) explains
retention, provenance and limits. **Copy RE diagnostics** copies exact identifiers, observed
intervals and server-log follow-up instructions; it performs no queries
or input downloads. Input-preparation rates use logical bytes and elapsed
preparation time, not measured network bandwidth.

**Inputs by target** in action details groups what the action's direct
dependencies produced by the target that produced it, using the recorded action
graph. A dependency's whole output counts even when the action read only part of
it, and source files, which no action produces, are not listed.

When buck2 runs an action locally and remotely at once, the attempt it cancelled
appears below the action's stages and is not part of them. **Analysis → Cancelled
attempts** lists every cancelled attempt and the stage it was in. A cancelled local
attempt that was still preparing inputs on the build machine can hold up the
remote attempt's input upload while it gathers local files to send. **Upload
breakdown** lists those uploads, and **Ranked findings** replays the critical path
without that wait.

Open **Analysis → Build Timeline** for recorded command lifecycle intervals, Buck's
reported critical-path model and daemon-wide counters as separate evidence.
It opens only when requested, not automatically when loading a capture.
`--json=command-profile` exports the selected run's typed profile with the normal
status/limitations envelope. Older traces without this evidence remain readable
and report the profile as unavailable; action timestamps do not reconstruct it.
Buck model durations are not observed activity intervals. Recorded model offsets
can be aligned approximately to the daemon Command start; the producer does not
record an error bound for that clock alignment. Without that anchor, offsets
remain unaligned rather than receiving invented timestamps.

**Action model CP** is the distinct longest-path calculation over recorded action
dependencies and durations. Its DAG-based what-if, ranking and cascade tools
remain available. The former timing-only Serial Chain, its `--json=serial-chain`
and `--json=levers` exports, and the derived optimal-cores bound have been removed:
nonoverlapping action timestamps do not establish a dependency chain.

Captures also retain artifact dependencies through reused producers, wherever an action
that ran lies below them. These are **structural connectors**, not executions: they
contribute no historical duration, and current execution spans take precedence when
available. Dynamic action aliases resolve through canonical action identities, never
similar display names. This preserves a path such as current A → reused B → current C
without importing an old B execution. Reused producers with nothing that ran below them
are named without their inputs: they are zero-duration leaves, so the critical path and
the cascade are the same as over the whole graph. Missing definitions and incomplete walks
keep the graph partial. Even a verified artifact graph is not a complete scheduling or
whole-command critical-path model.

## Build and test

From the Buck2 workspace:

    cargo build -p retrace
    cargo test -p retrace --lib --test cli_acceptance

[Validation](docs/validation.md) describes the complete gates and the
explicitly opt-in, renderer-specific pixel suite.

## Input

retrace ingests buck2 event logs itself — give it a log file, a
Command ID (the UUID buck2 prints), or `--last` for the newest
local log. Run from a terminal with nothing else, it opens the window on
a start page, with a table of the checkout's recent commands to pick from:

    retrace                        # pick one of this checkout's recent commands
    retrace <trace-id>             # fetch, convert, open the window
    retrace BUILD.pb.zst --json=critical-path
    retrace BUILD.pb.zst --stats --no-cache   # read once, write nothing
    retrace ingest --last --out=$DIR   # headless: for build pipelines

The start page has a tile for each way to open a command. **Latest invocation** opens the
newest command the list has, even one that the box or a heading's filter leaves out of
the table. It says which command that is, and which machine it ran on when its log is
not on this one. **Invocation by its ID** puts the keyboard in
the box above the table. **Local log or trace file…** opens a file dialog for an event log
or a trace; a dependency graph picked there opens the trace beside it. The dialog starts
in the log directory of the checkout, where the newest log is the last file.
**New to retrace?** opens the Getting started page.

Each row has when the command started, who ran it where the log says, its subcommand,
how it ended and how long it took, its Command ID, its targets and mode, the size of its
log and the directory it was started in. A command of the last hour is told by how long
ago it started, and any other by its day and time. Its options are left out of the table. A click
on a heading puts the table in that column's order. The button beside the Command and
Outcome headings chooses which of their values are listed. In its box, **Select all**
ticks every value and **Clear** unticks every one, so that one tick after it lists that
value alone: a value that turns up later is then left out too, until **Select all**.
Commands
buck2 runs for its own housekeeping, such as `clean-stale`, are left out until the box
searches for them.
Typing in the box above the table narrows it to the commands the text is found in,
by command line or Command ID. The box also opens what is not listed: a Command ID,
a link with a Command ID in it, or the path of a log or trace. **Enter** opens what the
box names, or the one command the text leaves in the table. Once a command is
open, the same list is under **Open → Buck2 invocations…**. `--last` shows the list
instead of opening the newest command when that command ran no actions.

A build of retrace that has a record of commands to ask lists more than this checkout's logs.
The table also has the commands you ran in the last week that have no log in this checkout,
on any machine, each with its machine and checkout under "Started in". It asks the record
for the newest 1,000 of them, unless the Preferences, or `[commands] max_listed` in the
settings file, say another number; a list that got as many as it asked for says that these
are the newest. A search is asked for as many. There, **Enter** in
the box searches everyone's commands for the words in it: in the command line, or as the
user, the machine or the Command ID. The line above the table says what the table shows and
what Enter does next: once the table shows what a search found, Enter opens the one command
left. Where the record knows people by name, two or three words in a row can also be
the first and last name of who ran a command, and the list says who it read them as.
A command from elsewhere has no log on this machine, and opening it fetches the log.
The open-source build has no such record, and lists local logs only.

**Open → Buck2 invocations…** also accepts queries, targets, audit, test and other
invocations. When no completed actions were recorded, the main window shows
a command profile: identity and outcome, a bounded terminal diagnostic when
available, lifecycle/phase hotspots, Buck's reported path and daemon resource
context. No popup opens automatically. Action timing, action critical path and
simulation are not applicable; zero actions alone do not mean a torn capture.
A no-touch build can still export a structural graph of its reused producers.
`--json=command-profile`, `--json=overview` and `--stats` work for these inputs.
Query-result stdout cannot be reconstructed from timing records. Dedicated
test-result/discovery and BXL-specific views remain follow-up work.

Ingesting writes `<id>-trace.json`, `<id>-execution.bin` (command/output
evidence), and, when available, `<id>-graph.json` under `--out=DIR`.
All are staged before publication, execution and graph before trace;
the renames are not one atomic operation. A validation refusal publishes
none of them. A publication I/O failure may leave a mixed generation,
which the headers' stamps detect and refuse. Keep the
execution store beside its trace when copying a converted capture.
A build with no usable dependency graph gets a trace and execution store
but no graph (an earlier graph for that build is removed). The viewer forms default to
`~/.cache/retrace` (never the
working directory — `retrace --last` runs from inside a repo); the
explicit `retrace ingest` verb defaults to `.`, like any exporter.
buck2 keeps
only the newest few local logs and the uploaded copy has a TTL, so these
artifacts can outlast the log they came from, for as long as the cache's size
limit (below) leaves them. For a record to keep, convert with
`retrace ingest --out=DIR`: a directory named that way is never trimmed. A Command ID
is looked for in every isolation directory of the checkout (`buck-out/*/log`). The
checkout is found as buck2 finds it, so this and `--last` work from any directory inside
one, a cell that has a `.buckconfig` of its own included. A
command picked from the table is looked for in the checkout that its record says
it ran in, if this machine has that checkout. One that is not local is fetched
from the same store `buck2 log show --trace-id` reads. The reader dispatches on the dep-capture schema
version stamped in the log and refuses unsupported versions by name. Logs
without dependency capture still provide action or whole-command observations;
they cannot supply an action dependency graph. No legacy converter is bundled.

An already-converted trace works as before:

    retrace build-trace.json       # sibling *-graph.json auto-detected

Opening an event log again reuses its completed conversion: Retrace reads the
invocation header to identify the build, then checks a small
`<id>-ingest-cache.json` receipt before scanning any event records. The receipt
binds the source file's identity/size/timestamps, `--phases`, converter version,
and all artifacts' file identities and matching generation stamps. Status
explicitly says `converting` or `reusing cached conversion`; headless JSON
stdout remains clean. Trace parsing, graph indexing and critical-path analysis
still run on every launch; this is not a persisted in-memory viewer snapshot.

Missing/changed outputs, changed inputs/options and unfinished or undecodable
logs reconvert. Linux and macOS use file identity and change timestamps;
other platforms fingerprint the source and all artifact contents before reuse,
so validation there reads those files even on a cache hit. Hashing is cancellable.
Older outputs without a receipt need one conversion to establish safe automatic
reuse; opening their trace JSON directly still works. `retrace ingest LOG
--out=DIR` always reconverts and refreshes the receipt. These files have no
Retrace TTL and survive exiting or interrupting the viewer. The cache has a size
limit: 20 GiB, unless the Preferences, or `[cache] max_gb` in the settings file,
say otherwise (0 is no limit). When a command is opened into the cache and the
cache is over the limit, the least recently used commands are removed. A command
that a retrace has on screen, or is converting or downloading, is never removed;
if that leaves the cache over its limit, retrace says so. **Open → Local
cache…** lists what the cache holds and removes commands by hand. **Open** in a
row shows that command in the window as the cache holds it, to see what it is
before it is removed; the list stays up for the next one. An external
cache cleaner may also remove them. A per-command writer lock
serializes publication and cache validation across processes, and a lock on the
whole cache lets one retrace at a time remove from it. Publication still
uses multiple renames; matching generation stamps detect interrupted writes.

`--no-cache` reads an event log or a Command ID in one pass and writes nothing:
no converted files are made, the cache is neither read nor added to, and the log
is read again the next time. It is for `--json`, `--stats` and `--summary`, which
print what they print from converted files, except that the build is called by
its event log, there being no trace file to call it by. A log that has to be
downloaded goes to a directory of its own under the system's temporary
directory, which is removed as soon as the log has been read. A retrace that is
killed leaves that directory behind; the next `--no-cache` run that downloads a
log removes it. It is quicker than converting a log that will be looked at once,
and slower than opening one that is already converted. It is refused with a
trace JSON, with `--out=` and `--graph=`, with `--action=action:N` (an action's
detail is asked for by its exact name), with `retrace ingest`, and for the
window, which opens converted files. `docs/contract.md` says what may differ.

Remote Command ID downloads and remote command-metadata lookup use Meta-only
services and are disabled in open-source builds. Local logs, local Command ID
resolution, recorded command/output evidence, and all offline analyses remain
available. See [integration boundaries](docs/integrations.md).

The observed-activity and command/output schemas change the converter version, so an older
cached conversion is rebuilt once when reopening its event log. An older
trace JSON opened directly stays readable, with limited/missing interval or
execution evidence rather than fabricated data.

A build-ID open checks an existing receipt's unchanged local source before
downloading another log copy. If that source has expired, direct trace-JSON
opening still works independently of Buck's log retention; automatic reuse does
not equate a bare UUID with a particular capture.

Results that depend on an incomplete capture or graph degrade to
`partial`; independent trace-only results do not require a graph.
`--json=health` carries the
build's `outcome`, the capture's state and a `graph` block reconciling
what the header declared with what loaded; `docs/contract.md` has the
rules. A corrupt auto-detected sidecar downgrades to a warning; a corrupt
`--graph=` argument refuses loudly. A sidecar written by another
conversion of the same build (of another copy of its log, by another version of the
converter, or with other options) is ignored with a warning: both headers carry the
stamp of the conversion that wrote them, and `--json` prints it as `trace.capture`. An open trace retains
its original file handle across atomic replacement; validation may require
reopening after a replacement or in-place mutation, but never mixes new
bytes with old offsets. A graph with a dependency cycle
is refused; `--repair-cycles` analyses it with the cycle edges dropped,
and everything computed on it is marked partial and is not a bound.

## Running a command again with its graph recorded

A build or a test that was run without `--log-action-graph` has no dependency graph: the
critical path buck2 reported is all there is, and nothing can be replayed. Its log still
says what was typed, in which directory and at which commit. Where a capture has no graph,
the Build overview and the window with the reported critical path offer **Run again with
the graph recorded…**. They do not offer it for a graph that was recorded and is not beside
the trace, nor for one that could not be used: the window with the reported critical path
says which it is.

The window shows the commands that run it again: check the commit out, change to the
directory, stop the Buck2 daemon the run would use, and the command line with
`--log-action-graph` added. A run records the actions it runs or looks up itself. A daemon
that has built the command before, or is building it for another command, leaves it nothing
to record, so that daemon is stopped first, and with it any other command it is running.
The command line also says that retrace wrote it (`--client-metadata id=retrace`), in place
of the tool that first wrote it; buck2 records that with the command.

**Copy the commands** copies them. **Build everything again** gives the run an isolation
directory of its own, so that nothing an earlier build left is reused and the timings are
those of building. Without it, what was built before is looked up in the cache: the log
holds every action, and the timings are those of looking things up.

What no log holds is said, and not made up: uncommitted changes the command first ran with,
a commit the log does not name, a directory the log does not place in its checkout. The
Build overview has a **Commit** row where the log names one.

A build of retrace that has a way to run the commands on a machine of its own offers that in
the same window. It shows what it would send, word for word, and starts nothing until its
button is pressed. The open-source build has no such way.

Only `build` and `test` are run again: a second `run` or `install` does more than build.

## Loading concurrency

Ingestion parallelizes full protobuf decoding, independent action projection,
and ordered JSON serialization with bounded queues. The viewer can parse its
trace and graph concurrently, then preserves the usual run/pairing checks
before constructing the critical path. Graph-file generation checks guard
against adopting a sidecar that changed during speculative loading. `--summary`,
`--stats` and `--json` parse the two files concurrently too, and print what
they print reading the trace first. With `--no-cache` the threads that serialize
the trace's rows read them too, each the rows it made, and the graph's rows go
to the graph loader without being written. The cache format and capture-quality
rules are unchanged.

Worker counts adapt to available cores. The normal ceilings are four native
decoders, twelve trace serializers, four graph serializers, sixteen graph
parsers, and sixteen trace-JSON parsers. These pools do not all run at once.
Overlapping trace/graph loading shares one budget, including its coordinating
callers; small CPU allocations and small inputs use serial/inline paths. With
fewer than four cores the two files are read one after the other. `--summary`,
`--stats` and `--json` also read them one after the other on four or five
cores when the graph file is under half of the trace's size: read at once,
the trace would have a single thread there. Once both files are read,
joining a large trace to its graph uses up to eight threads, and then one
beside the caller; they are not part of the loading budget. `--threads=N` is
an upper bound for trace-JSON parsing, also capped by hardware and the
overlapping-load budget. `0` means automatic and `1` parses inline. It is not
a native-ingest or process-wide thread-limit flag; `retrace ingest` does not
accept it.

Queues have byte/record flush targets and fixed live slots, not a hard RSS
limit: the retained graph, allocator overhead and accepted oversized records
are additional. Replacing an already-open view can temporarily retain that
view while a new one loads, and cancellation is cooperative. Retrace does not
change huge-page policy or any system-wide memory setting.

## Sequential critical-path experiments

In **Critical path** (a button on the menu bar, also under **Analysis**), right-click a
strip segment or table row and choose **Cascade…** below **Simulate as cache hit**. The
companion window starts from the current manual overrides and
repeats up to 100 times, or as often as **Maximum removals** says, up to 1,000:
find the current critical path, set its longest positive-duration action to
zero, and recompute the path. It chooses from the new path at every step, not
the original longest actions or the actions with the largest standalone
savings. A tied alternate path can make a removal save nothing; the next
removal can still help.

Steps that ran side by side hold the path up together: removing all but the
last of them saves next to nothing. With **Fold runs that save little** on, a
run of three or more removals in a row that save under 1% of the starting path
between them is one row. It says how many removals it holds and of which
kinds, the longest duration that one of them took out, and what they save
between them. So no row hides 1% or more, and the removals that shorten the
path each keep a row. The arrow of a folded row lists its removals under it.
Rows are folded in the order of the experiment only.

The background experiment shows the chosen actions, CP after each removal,
sequential marginal saving, and cumulative saving. It does not change the
manual scenario until **Apply first N removal(s) to overrides** is clicked.
Cancel retains completed rows; changing the scenario invalidates old results.
Removing means zero duration, distinct from **as cache hit (lookup only)**.
These are conditional replays of recorded durations and dependencies with
unlimited resources, not forecasts of actual build wall time. Existing manual
rows show leave-one-out marginal savings; those need not sum, unlike the
cascade's sequential deltas.

Column headers sort the displayed rows; the rows scroll under them, and
horizontal scrolling keeps every column accessible in a narrow window. **Step**
and **Apply first N** always refer to the
original experiment order, not the current sort. **Entered CP** / **Left CP**
count actions entering/leaving the selected path after that removal, not work
created or deleted; tied paths may produce another representative path.

The Critical Path step arrows and slider reveal and highlight the corresponding
table row, including when the table is sorted.

For reproducible headless analysis starting with no manual overrides:

    retrace build-trace.json --json=cp-cascade --cascade-steps=20 --compact

The default is 20 steps; `--cascade-steps` accepts 1–1000, and each step is a
pass over the whole graph. `--topk` limits
displayed rows, not experiment length. This topic refuses `--simulate`, `--scale`
and `--simulate-config` rather than silently ignoring them. Clear GUI overrides
when comparing it with a GUI cascade.

## Timeline navigation

- **Ctrl+Shift+wheel** zooms time horizontally; **Ctrl+wheel** changes lane height.
  On macOS, **Cmd+wheel** and pinch also zoom time.
- **+ / −** zoom time; **[ / ]** decrease/increase lane height.
- Wheel scrolls lanes; **Shift+wheel** pans time.
- Right-click the bottom overview for zoom buttons and **Reset view**. Reset fits
  the full time range, restores configured lane height and scrolls to the first
  lane, without clearing filters or selection.
- **F** fits time; **Shift+F** fits both time and lanes.

## A window that a program can drive

`retrace --control` opens a window that a program on the same machine can look at and
drive: a script, or an AI model that shows someone around a build. The program asks the
window for one thing at a time with `retrace ctl`: what is in it (`look`), a picture of
it (`shot`), a press (`click`), a key, some text, a number for a number box or a slider
(`set`), an action to select, or a note to leave beside something for the person to read.

A window can be driven only if it was started with `--control`. It says so in a strip
across its top, which also says what a program last did, and has a button that stops it
for good. Only programs that run as the same user on the same machine reach it. Nothing a
program does acts outside the window: for a program the window starts no run, removes
nothing at a press, shows no file dialog, changes no settings, copies nothing, opens no
link and fetches nothing. A window that is covered by another window or minimized still
answers, and says why it takes no press.

[Driving the window from a program](docs/driving.md) is the manual, with every command
and a worked example. `retrace ctl help` prints it.

## Window title and version

The title bar names the command on screen by its Command ID, the UUID that buck2
gives every command, and then by its targets:
`retrace — b3a1820a-d7e2-42e9-a266-b15533946c01 — //a:a, //b:b`. A command that
recorded no targets is named by the file it was read from.

`retrace --version` says which build of retrace a program is, for example
`retrace build a9993e364706`. The digits are the first twelve of the SHA-1 of the
file that holds retrace's code, which `shasum` or `sha1sum` prints for the same
file. That file is the program file, except in a build that keeps the code in a
shared library, as Buck's development modes do; such a build is known by the
library. A build that was given its source revision at compile time, in
`BUCK_SCM_REV` or `VERGEN_GIT_SHA`, prints that revision instead. In the window,
**Help → About retrace** shows the same for the program that is running.

## Settings

**View → Preferences…** sets what people change most: the color scheme, the
height of a timeline row, whether the in-flight strip and the lane gutter are
drawn, whether popups open inside the main window, the size limit of the
local cache, and how many commands the list asks for. **Save** writes them to
the settings file and puts them in use at
once. It changes only the lines that say those settings and leaves the rest of
the file, comments too, as it is. A file that is written in a way it cannot
change safely is left alone, and the window then says what to change in it by
hand. A file that is read-only is left alone too.

The window is dark or light as the system is. Both looks are made so that
words are at a contrast of 4.5:1 or more against what they are written on,
which is what the Web Content Accessibility Guidelines ask of text. The picture
tests hold the window to that as far as they go: the words of each scene they
draw are measured in both looks with the built-in colours, and a timeline and
an action's detail are measured under the ready-made palette below as well.
They do not measure a state of the window that no scene draws, text with no
letter or digit in it (an arrow on a button, a dash), the words of a part that
takes no press, or words that something else is drawn over.

The settings file is an optional TOML file that retrace reads at startup:
`$RETRACE_CONFIG` if set, otherwise `retrace/config.toml` in the platform's
config directory (`~/.config/retrace/` on Linux,
`~/Library/Application Support/retrace/` on macOS). It sets colours
(`[colors.class]`, `[colors.stage]`, `[colors.ui]`), view defaults
(`[appearance]`, `[behavior]`) and where the command profile's build link goes:

    [links]
    # `{id}` is replaced with the build ID; "" removes the link.
    build = "https://example.com/builds/{id}"

Without a `build` setting, a Meta build links to the Buck UI and an
open-source build shows no link.

A section or a key that retrace does not know is not used, and the rest of the file
is. Retrace names it in a warning when it starts, and the Preferences window lists it.
A mistyped name is told the same way, and so is a number outside what its setting
takes, in place of which the built-in one is used. A file that is not TOML, or that
gives a setting a value of the wrong kind, is refused whole, with the reason.

A retrace from before `[commands]` was a setting is stricter: it refuses a whole file
that has `[commands]` in it, or anything else it does not know, and goes by its
built-in settings, the size limit of the local cache included. The next command it
opens can then remove commands from a cache that the file allowed to be larger. If
such an older retrace still runs on the machine, give one of the two a settings file
of its own: start it with `RETRACE_CONFIG` set to the path of a file, and keep
`[commands]` out of the file that the older one reads.

There is a ready-made palette for colour vision deficiency. People who cannot
tell certain colours apart can still tell its colours apart:

    [colors]
    scheme = "color-vision-deficiency"

It recolours the action classes, the stages, failure and success with hues that
stay apart without red-green or blue-yellow vision, and greys that differ in
lightness. Execution gets one colour of its own in every stage bar; in the
built-in palette one action's execution takes the action's class colour. A
colour set by name in the same file is applied over the scheme.

The size limit of the local cache, in GiB (0 is no limit):

    [cache]
    max_gb = 20

The most commands that the list asks a record of commands for, from 10 to 5000:

    [commands]
    max_listed = 1000

For headless action evidence, use `--json=action-detail --action=EXACT_NAME`
or `--action=action:N` with a selected trace action index. It reads one bounded
source record and exports chronology, coverage, stage-counter provenance and
diagnostic explanations without downloading inputs or loading the graph.

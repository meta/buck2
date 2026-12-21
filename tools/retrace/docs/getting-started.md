# Getting started

Retrace shows what a buck2 command did and where its time went: every action it
ran, when each ran and for how long, and what each was waiting for.

## Open a command

Start `retrace` in a checkout with nothing else on the command line. The window
opens on a start page: a tile for each way to open a command, and under them a
table of the checkout's recent commands.

- **Latest invocation** opens the newest command the list has, and says which
  that is.
- **Local log or trace file…** opens a file dialog, for an event log or a
  conversion (`.retrace`). It starts in the checkout's log directory.
- Click a row to open that command.
- Type in the box above the table to narrow it, by command line or Command ID.
- The box also opens what is not in the table: paste a Command ID, a link with
  a Command ID in it, or the path of an event log or a trace.

From a terminal, `retrace --last` opens the newest command, and
`retrace <Command ID>` or `retrace <file>` opens the one it names. Once a
command is open, **Open → Buck2 invocations…** has the same table.

Any event log shows the command's actions. The critical path of the action
graph and the what-if tools also need the command's dependency graph, which
buck2 records when the command is run with `--log-action-graph`.

## Read the window

The big panel is the timeline. Time runs from left to right, and each bar is
one action. A bar's colour is the action's class, which the chips on the menu
bar name: the kind of thing that the action builds, or `cache` where a cache
served the action. [The honesty contract](contract.md#what-kind-an-action-is)
says which kind an action is of, in its section "What kind an action is". A
`buck2 test` command also has a bar for each test listing and each test
process, after its build, in the lanes that the build leaves free. What the
command itself did has bars there too: a wait for another command, a sync of
the file watcher, the sending of a file to a device.

- Click a bar for the action's details: its target, how long it took and the
  stages its time went to. A test's details also name its test cases, with how
  each ended and how long it took.
- **Critical path** opens the longest chain of actions that each had to wait
  for the one before. Start there to see what made a command slow. While the
  dependency graph of a large build is still being read, it shows the path
  that buck2 reported, and changes over once the graph is read.
- **Build timeline** shows the whole command on one clock: startup, analysis,
  actions and installation.
- **Analysis** has the other reports, among them an overview of the build, its
  longest and its failed actions, and the what-if scenarios.

**Help → Parts of the window, and keys** names every part of the window and
lists what the mouse and the keys do; the `?` key opens it too. The **View**
menu has what the timeline does at a key, each with its key beside it. A small
"i" in a circle after a label says what the label means when it is pressed. **Help → Stage
glossary** says what each stage of an action means.

## Make it yours

- **View → Preferences…** sets the color scheme, one of which is for color
  vision deficiency, the height of a timeline row, the size limit
  of the local cache and more. They are kept in a settings file, which sets
  more than the window does: see [Settings](../README.md#settings).
- Retrace keeps its conversion of every command it opens, so that opening the
  command again skips the conversion. **Open → Local cache…** shows what is
  kept and removes what is no longer wanted. The cache is held to 20 GiB unless
  the Preferences say otherwise.
- The title bar names the command on screen by its Command ID.
  `retrace --version` and **Help → About retrace** say which build of retrace
  is running: see [Window title and version](../README.md#window-title-and-version).

## When something goes wrong

**Report a problem**, under **Help** and at the right end of the bar in a window
wide enough for it, starts a report: it shows the lines a report begins with,
which say which retrace this is and which command is on screen, copies them,
and links to where reports go. The lines can be copied once retrace has read
which build it is, which takes a moment. The word beside the button is this
retrace's version, and opens **Help → About retrace**.

## Read more

The [README](../README.md) is retrace's manual. [The stage taxonomy](stages.md)
defines the stages and says who measured each one, and
[The honesty contract](contract.md) has the rules that every number retrace
shows follows. In the program, all of these are pages of the Help menu.

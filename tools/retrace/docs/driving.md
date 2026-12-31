# Driving the window from a program

A retrace window can be looked at and driven by a program on the same machine:
a script, or an AI model that is showing someone around a build. The program
opens a build, presses what a person would press, and leaves notes that point
at what to look at. The person at the window sees all of it, and can stop it.

`retrace ctl help` prints this page.

## What a program can do, and what it cannot

- Nothing can be driven unless that was asked for. Only a window that was
  started with `--control` listens to programs. It says so in a strip across
  its top, which also says what a program last did. The strip has a button,
  **Stop it**. Once it has been pressed, no program can drive that window
  again. A program can press it too, which stops every program, itself
  included. The strip then says so for a few seconds and goes away. It stays
  while a program's notes are still in the window: it has the button that
  removes them.
- Only your own programs on this machine reach the window. It listens on a
  socket file in a directory that only your user can open, and it checks that
  whoever connects runs as your user. Nothing listens on the network.
- A program can look, press, type, set a number and point, and can ask for a
  picture of the window. Nothing it does acts outside the window. For a
  program the window starts no run, removes nothing from its cache at a
  press, shows no file dialog, saves no file, changes no settings, copies
  nothing to the clipboard, opens no link, and fetches nothing from another
  machine. "What the window refuses" below has the whole list. A picture goes
  to the program that asked for it, and that program is what writes it to a
  file.
- Every popup of such a window is drawn inside the window, so the program and
  the person see the same thing. Once **Stop it** has been pressed, popups are
  windows of their own again, as the settings have it.

## Start a window

```
retrace --control                  a window with no build in it
retrace --control build.pb.zst     a build, from its event log or its trace
retrace --control COMMAND-ID       a build, by the ID buck2 printed for it
retrace --control --last           the newest build of this checkout
```

The window can be driven from the moment it opens. `retrace ctl windows` lists
the windows that can be driven, one to a line: the ID of the window's process,
then what its title bar says. A window that listens and does not answer within
two seconds is listed as `(does not answer: it is busy, or it is stopped)`.
With no window to list, it prints nothing, exits with 0, and says on standard
error where it looked.

With one such window open, every command goes to it. With several, name one by
its process: `retrace ctl --window=41234 look`.

### Where the window listens

A window listens on a socket file that is named after its process,
`41234.sock`, in a directory called `retrace-control`. That directory is made
in the first of these that the environment names: `XDG_RUNTIME_DIR`, then
`XDG_CACHE_HOME`, then `.cache` in `HOME`. `RETRACE_CONTROL_DIR` names another
directory to use in its place, by its whole path. The directory has to be
yours, and closed to every other user.

`retrace ctl` looks for windows in the directory that the same rule gives it.
So a window and a program find each other only if these variables say the same
to both. A shell that a tool starts for a program may lack the
`XDG_RUNTIME_DIR` of the desktop that the window was started from. The window
says where it listens as it starts, on its standard error, and in the text
that shows when the mouse pointer rests on the words of its strip.
`retrace ctl` says where it looked when it finds no window there. If the two
differ, give `retrace ctl` the window's directory in `RETRACE_CONTROL_DIR`.

## Look, act, wait, look again

Each `retrace ctl` command asks the window for one thing and prints its answer.
The window answers once it has done what was asked, so a command that has
returned has happened. The window does one thing at a time, in the order it
was asked, and answers one program at a time.

A program cannot see the window. It asks what is in it:

```
$ retrace ctl look
window “retrace — aaaa-bbbb — root//cli:buck2” 1450x900
  @1 button “Open”
  @2 button “Analysis”
  @3 button “View”
  @4 button “Critical path”
  @5 button “Build timeline”
  @6 button “Help”
  @7 label “object”
  @8 label “other”
  @9 label “graph: 12 edges | CP 5.8 s”
  @10 button “Beta”
  @11 button “Report a problem”
  @12 button “Timeline overview”
  @13 part
  @14 part
  @15 part
  @16 button “Stop it”
  @17 label “A program that you run on this machine can drive this window.”
```

The first line is the window: its title, and its width and height in points.
Each line under it is one part of the window: a reference to name the part by,
its kind, and the words on it. After the words come what a part holds if it
holds something else (`holds`: the text in a text box, the number in a number
box or a slider), what an empty text box hints at (`hint`), and in parentheses
whether the part is `disabled`, `checked`, `unchecked`, `partly checked`,
`selected` or `has the keyboard`. A line break in a part's words is printed as
`\n`. The parts of a popup are listed under it, further in.

The kinds are `button`, `label`, `link`, `text box`, `checkbox`,
`radio button`, `radio group`, `dropdown`, `slider`, `number box`, `color`,
`image`, `progress`, `window` for a popup, `panel`, `resize handle`,
`scroll bar`, and `part` for anything else. A part is listed if it says
something, takes a press, or is a popup or a text box. `look --all` also lists
what only holds other parts together, as a `group`.

Then the program acts on a part, waits until the window has come to rest, and
looks again, because acting changes what is there:

```
$ retrace ctl click "Critical path"
pressed button “Critical path”
$ retrace ctl wait
the window is at rest
$ retrace ctl look --in="Critical Path" --find=steps
window “retrace — aaaa-bbbb — root//cli:buck2” 1450x900
  @18 label “9 steps · 5.8 s dependency-model duration”
  @19 label “Top 5 steps individually save 5.1 s; simulating all 5 together saves 4.8 s — they overlap.”
```

The timeline is drawn as a picture, so its bars are not among the parts.
`select`, `show` and `state` are the commands for the timeline.

## Name a part

A command that acts on a part takes one of these:

- A reference, as `look` printed it: `@4`. A reference names a part for as
  long as it is the same part: it is still there, of the same kind, with the
  same words on it. Once the part is gone, or another part has taken its
  place, the command fails and says so. Look again. A part that is there
  again later, as the parts of a popup are when the popup is opened again,
  has the reference that it had.
- The words on it: `"Critical path"`. Upper and lower case are the same. A part
  that says just these words is taken before one that has them among others.
  What a text box holds and what it hints at are words of it too, so an empty
  text box is named by its hint.
- A place: `at:640,300`, in points from the top left corner of the window.
  This is how to press something on the timeline. A place has to be inside
  the window.
- `@selection`: the bar of the selected action on the timeline.

Words that fit several parts name none of them. The command fails, and lists
the parts with their references:

```
$ retrace ctl click "critical path"
not done: 2 parts say “critical path”: @4 button “Critical path”, @20 window “Critical Path”. Name one by its reference, or tell them apart with --in=TITLE, --role=KIND or --nth=N
```

Tell such parts apart with `--in=TITLE` for the popup the part is in,
`--role=KIND` for its kind as `look` prints it, or `--nth=N` for one of those
that fit, counted from 0:

```
$ retrace ctl click --role=button "critical path"
pressed button “Critical path”
```

## The commands

Every command prints what the window answered. A command exits with 0 if it
was done and with 1 if it was not: the first line it prints then starts with
`not done:` and says why. That is so whoever found that it could not be done:
the window, or `retrace ctl` itself, which finds no window to ask, gets no
answer, or cannot write a file. It exits with 3 if it was done and the window
refused something on the way, which the lines that start with `refused:` name.
All of this is printed on standard output.

It exits with 2 if the command line was not understood. It then says why on
standard error, with the list of commands, and prints nothing else: an option
that is not one, such as `--jsno`, does not print this page.

With `--json` before the command, the answer is printed as one line of JSON
instead. It has `ok`, which is `true` if the command was done; `error`, the
words after `not done:`, if it was not; `result`, if there is one; and
`refused`, a list of what the window refused, if it refused something. The
`result` of a command that answers with a sentence is that sentence, as
`said`:

```
$ retrace ctl --json wait
{"ok":true,"result":{"said":"the window is at rest"}}
$ retrace ctl --json click @999
{"ok":false,"error":"@999 is not a reference that look has given: look first"}
```

Where an answer quotes the words on a part, or words that the command gave,
they are cut at 60 characters, with an ellipsis where they were longer. What
`look` lists is not cut.

### look

`retrace ctl look [--in=TITLE] [--find=TEXT] [--all] [--max=N]`

Lists the parts of the window. `--in` lists one popup, by its title or a part
of its title. `--find` lists the parts that have the text in their words, as a
flat list. `--max` is the most parts to list, 200 unless it is given: the last
line says how many were left out. `--all` adds the parts that only hold other
parts together.

```
$ retrace ctl look --find=simulate
window “retrace — aaaa-bbbb — root//cli:buck2” 1450x900
  @21 button “Simulate: admission waits removed”
```

What `look` prints has no places in it. `retrace ctl --json look` has: its
`result` holds

- `windows`, a list with one entry, the window. It has `title`; `main`, which
  is `true`; `size`, its width and height in points; and `parts`.
- For each of the `parts`: `ref`, the number after the `@`; `depth`, how many
  parts it is inside; `role`, its kind; `text`, the words on it; `holds` and
  `hint`, as above; `is`, the list that `look` prints in parentheses; `rect`,
  where it is, as left, top, width and height in points from the top left
  corner of the window; and `pressable`, which is `true` if a press does
  something to it. `text`, `holds`, `hint`, `is` and `pressable` are left out
  of a part that has none.
- `left_out`, how many parts `--max` left out.
- `unseen`, which is `true` if the window is not in view and this is what it
  last drew. It is left out otherwise.

The middle of a part's `rect` is the place that a press with the pointer goes
to.

### state

`retrace ctl state`

Says what the window shows, as JSON: whether a build is open (`showing` is
`command`, `opening` or `nothing`), the build, the selected action, the stretch
of time in view on the timeline, the text in the Find box, the titles of the
open popups, the notes, whether the window is at rest, and whether it is
`hidden`: covered by another window or minimized, where the person does not
see it. Times are in seconds from the build's start. The worked example below
prints one.

### shot

`retrace ctl shot FILE`

Writes a picture of the window to FILE, as a PNG: what the person at the
window sees, the strip and the notes included. A place in the picture is the
same place in the window, whatever the screen, in the points that `at:X,Y`
takes and that `--json look` gives each part's `rect` in. So what is at
120,340 in the picture is what `click at:120,340` presses.

```
$ retrace ctl shot window.png
wrote window.png: a picture of the window, 1450x900
```

The picture is drawn a moment after it is asked for. A popup or a note that
has just come up fades in, and by then it is all there. The picture is at the
size that the window had as it was drawn.

The window draws the picture itself, and not from the screen. It draws it
when the window system gives the window a turn. There are two kinds of turn:

- The window is told to draw a frame. The picture is drawn from that frame,
  whether or not the frame then gets to a screen.
- The window system says that the window is covered by another window or
  minimized. The window is then told to go on without drawing. It draws a
  frame of its own for the picture, at the size that the window has now.

So a picture needs no screen. It is what the person would see with the window
in front of them. This was tried with the window in view, covered by another
window, on another desktop, and with the screen asleep: each gave a picture.
A minimized window and a locked screen were not tried.

No picture can come where the window gets no turn at all. A desktop may stop
telling a window to draw once nobody sees it, without saying that the window
is covered: under Wayland a window is told to draw only when the desktop is
ready to show a frame of it. The window then never starts on the picture.
After 14 seconds `shot` prints `not done: the window did not answer in time:
it is busy, or it is stopped`, and exits with 1, as any other command does
then. Ask the person to bring the window to the front, and ask again.

A window that has its turn and still has no picture says why. It says so at
once if the window is larger than its graphics card draws a picture of. If
the graphics card does not hand the picture back within 5 seconds, it says
that.

The window hands the picture to the `retrace ctl` that asked, which writes the
file. The window writes none. The picture is written beside FILE and moved
over it once it is all there: a picture that FILE held before is whole until
the new one takes its place. If it cannot be written, `shot` prints `not done:
the picture was not written to FILE`, with why. With `--json`, `shot` prints
the name of the file and the picture's width and height, and not the picture.

The picture comes in the window's answer, as a PNG in one line of text. How
long that line is goes by the window's size in points, whatever the screen,
and by what the window shows. For a window of 1500 by 950 points it has been
between 0.1 and 0.6 MB. At the very most it is about four bytes for each
point of the window: 5.7 MB for that window, and 33 MB for one of 3840 by
2160 points. Nothing cuts it short, and the window and `retrace ctl`
each hold all of it in memory, a few times over, while it is handed over.

`look` and `state` say more exactly what the window shows, and cost less to
read. A picture is for what they do not say: how the timeline looks, where
things are, what stands out.

### click

`retrace ctl click [--pointer | --right | --double] PART`

Presses a part. How the press is made goes by the kind of part, and the answer
says which way it was:

- A `button`, a `checkbox`, a `radio button`, a `link` and a `dropdown` are
  pressed as the part itself. The press arrives wherever the mouse pointer is,
  even if a popup or a note lies over the part, or the part is scrolled out of
  sight. The answer is `pressed button “Critical path”`.
- A part of any other kind is pressed with the pointer: the pointer goes to
  the middle of the part and presses there. A press with the pointer goes to
  whatever is on top at that place. If a popup or a note lies over the part,
  that is what takes the press. So the answer says no more than that the
  pointer pressed where the part is: `pressed label “9 steps” with the
  pointer`. Look again, or take a picture, to see what it did.
- A place and `@selection` are always pressed with the pointer. The answer is
  `pressed the place 640,300`, or `pressed the selected action`.

`--pointer` presses with the pointer whatever the kind of part. `--right`
presses the second mouse button there, which is how a menu of the timeline
opens: the answer ends `with the second button of the mouse`. `--double`
presses twice there within one frame, which the window takes for a double
click: the answer ends `twice with the pointer`. A part inside something that
scrolls is scrolled into view before the pointer goes to it.

A part that is disabled takes no press, with or without the pointer, and the
command is not done: `button “Save” is disabled: it takes no press now`.

```
$ retrace ctl click "dependency-model"
pressed label “9 steps · 5.8 s dependency-model duration” with the pointer
```

A menu is a part like any other. Press it, then press what it holds:

```
$ retrace ctl click @2
pressed button “Analysis”
$ retrace ctl click "What took longest"
pressed button “What took longest”
```

The answer to a press comes a few frames after it, with what it led to at
once on screen. What takes the window longer is waited for with `wait`.

### hover

`retrace ctl hover PART`

Rests the mouse pointer on a part, so that the window shows what it has to say
about the part. `look` then lists that too. The pointer stays there while the
program only looks. It is taken away when the program next acts, and what the
window said about the part goes with it.

```
$ retrace ctl hover "Build timeline"
pointed the mouse at button “Build timeline”
$ retrace ctl look --find="recorded clock"
window “retrace — aaaa-bbbb — root//cli:buck2” 1450x900
  @22 label “Startup, analysis, actions and installation on one recorded clock”
```

### type

`retrace ctl type [--into=PART] [--keep] [--enter] TEXT`

Types text into the text box that has the keyboard, or into the one that
`--into` names. The text takes the place of what the box holds, unless `--keep`
adds it at the end. `--enter` presses Enter after it. Text that starts with
`--` goes after a lone `--`: `retrace ctl type -- --verbose`.

The answer names the box by the words on it, or by its hint if it has none.
If no text box has the keyboard and `--into` names none, the command is not
done: `no text box has the keyboard: name the one to type into with --into`.
If `--into` names a part of another kind, it says that the part `is not a text
box`. A number box or a slider takes its number from `set`.

```
$ retrace ctl key cmd+f
pressed cmd+f
$ retrace ctl type link
typed “link” into text box “substring, or a digest prefix”
$ retrace ctl look --find=matches
window “retrace — aaaa-bbbb — root//cli:buck2” 1450x900
  @23 label “5 matches — Enter jumps to the first, N / Shift+N cycle”
```

### key

`retrace ctl key KEYS`

Presses a key: a letter, a digit, or a name such as `escape`, `enter`, `tab`,
`space`, `up`, `down`, `left`, `right`, `pageup`, `pagedown`, `home`, `end`,
`delete`, `backspace` or `f5`. Keys to hold go before it with a plus sign:
`cmd`, `ctrl`, `shift` and `alt`. `cmd` is the Command key on a Mac and the
Control key elsewhere. Several keys in one argument are pressed one after
another: `"down down enter"`. A name that is none of these is not pressed, and
nothing of the argument is: `hyper is not a key to hold`, or `anykey is not a
key`.

A key goes to the part that has the keyboard. A text box keeps the keyboard
for as long as the person leaves it there. Any other part that a program gave
the keyboard to, as `tab` does, loses it once the window is out of the
program's hands, two seconds after the program last acted: press the keys that
belong together in one command.

```
$ retrace ctl key "cmd+a backspace escape"
pressed cmd+a backspace escape
```

### set

`retrace ctl set PART NUMBER`

Sets the number of a number box or of a slider. The part is asked to hold the
number, as a screen reader asks it: nothing is typed and the pointer is not
moved, so this works on a part that is covered or scrolled out of sight.
`look` lists what such a part holds, which is how to read its number back.

A number box often has no words on it: name it by its reference. A slider is
named by its words, and `--role=slider` tells it from the label beside it that
says the same.

A part of another kind takes no number: it `is not a number box or a slider`.
One that is disabled takes none either: it `is disabled: it takes no number
now`. A slider that only the pointer can move `takes no number from a
program`. A number outside what the part takes is not set, and the answer says
what the part takes. If the part does not hold the number as it was given, as
a part of whole numbers does not hold 2.5, the answer says what it holds: `set
slider “Step” to 2.5: it holds 3`. If the number took the part away, the
answer says so: `it is no longer there to say what it holds`.

```
$ retrace ctl set --role=slider Step 3
set slider “Step” to 3
$ retrace ctl look --in="Critical Path" --find=step
window “retrace — aaaa-bbbb — root//cli:buck2” 1450x900
...
  @26 slider “Step” holds “3”
...
$ retrace ctl set --role=slider Step 40
not done: slider “Step” takes 1 to 9: 40 is outside that
```

### select

`retrace ctl select NAME`

Selects an action by its name, or by a part of its name that no other action
has, and brings its bar into view. A test of a `buck2 test` command, and a part
of the command's own work, is selected by its name as an action is. The window
opens the action's details, as it does
for a click on the bar. `shift+escape` closes them again, and the action stays
selected.

```
$ retrace ctl select "symlink tree"
selected root//cli:buck2 (symlink tree), which starts at 5.800 s and takes 0.050 s
```

The time is the ruler's, which `show` takes. In a build whose ruler does not
start with the command, such as one with a bar that starts before its command
does, the answer says so and adds when the bar started, in the words of the
note at the pointer: `which starts at 0.000 s on the ruler and takes 7.000 s;
it started 5.0 s before the command`.

A name is taken whole before it is taken as a part of one, and as a part of one
whatever its case. If actions of different names have the text, none is
selected: `3 actions have “link” in their names, among them`, then up to five
of the names. If several actions have the very same name, the one that took
longest is selected, and the answer ends `: the longest of the 4 actions of
that name`. If none has it: `no action has “link” in its name`. For a command
that ran tests, these answers say `actions and tests` and `action or test`: `no
action or test has “link” in its name`. For one whose own work has bars on the
timeline, such as a wait for another command, they say `actions and parts of
the command's own work` and `action or part of the command's own work`, and
with both `actions, tests and parts of the command's own work` and `action,
test or part of the command's own work`. In a window with no build: `no command
is open: open one first`.

### show

`retrace ctl show FROM TO`

Shows a stretch of the build on the timeline: two times in seconds from the
build's start, the earlier one first. A stretch that runs past the end of the
build is moved back to end there. Here, from 5 seconds in to the end of a
build that took 5.85 seconds:

```
$ retrace ctl show 5 5.85
the timeline shows 5.000 s to 5.850 s
```

### point and unpoint

`retrace ctl point PART NOTE`

Draws a frame around a part and puts the note beside it, for the person at the
window. The window writes `Note from the program:` over each note, so that the
person knows who says it. A note is cut at 300 characters.

A note stays until what it is at is gone:

- A note at a part stays until the part is gone, or is another part.
- A note at `@selection` stays with the action that was selected as it was
  left. It goes once another action is selected, or none is.
- A note at a place stays until it is taken away.

A second note at the same part, place or action takes the place of the first,
and a window keeps 8 notes at most: one more takes the oldest away, and the
answer then ends `, and took the oldest note away to make room`. `unpoint`
takes every note away, and so can the person, with **Remove the program's
notes**. A press on a note takes that one away, and never reaches what the
note lies over. `look` lists each note as a button whose words start with
`Note:`, and `state` lists what each is at.

A frame is drawn over everything, also over a popup that covers the part.
Close what is in the way first.

```
$ retrace ctl point "Build timeline" "Startup, analysis and actions on one clock."
left a note at button “Build timeline”
$ retrace ctl point @selection "The last action of the build."
left a note at the selected action
$ retrace ctl look --find="Note:"
window “retrace — aaaa-bbbb — root//cli:buck2” 1450x900
  @29 button “Note: Startup, analysis and actions on one clock.”
  @30 button “Note: The last action of the build.”
$ retrace ctl unpoint
took 2 notes away
```

### wait

`retrace ctl wait [--for=TEXT] [--gone=TEXT] [--seconds=N]`

Waits until some text is on screen, or until it is gone, and with neither
until the window has come to rest: no build is being opened, and no analysis,
simulation or dependency graph is being worked out. A list that is still being
read, as the list of commands and the local cache are when they open, is not
waited for in this way: wait for words of the list with `--for`.

It waits 30 seconds unless `--seconds` says otherwise, and 120 at most. If the
time runs out, the command is not done, and says what it still waited for:
`the time is up: “Opening” is still on screen`, `is not on screen`, or `the
time is up: the window is still at work`.

```
$ retrace ctl wait --for="dependency-model" --seconds=10
“dependency-model” is on screen
```

### open

`retrace ctl open WHAT`

Opens a build in the window: the path of an event log or of a conversion
(`<Command ID>.retrace`), or a
Command ID whose log is on this machine. It answers once the build is on
screen, with what `state` answers: the worked example below has one. Opening
an event log converts it, and retrace keeps the conversion in its local cache,
as it does for a person. As for a person too, the cache is then brought back
under its limit: the builds used least recently are removed from it.

A build that cannot be opened is not opened, the command is not done, and the
build that was on screen stays. The answer says why, and so does the window:
over a build, in a popup titled **Open failed**. This is also what comes of a
Command ID that has no log on this machine: the window fetches none for a
program, and the answer ends with that refusal. Other answers of an `open`
that is not done:

- `names nothing to open`: it is neither a Command ID, nor a path that ends
  as the name of an event log does, nor the path of a file that is there.
- `is not an event log, a Command ID or a .retrace file`: the file is there,
  and is none that retrace opens. A trace JSON is such a file.
- `is being opened: wait for it, then ask again`: the window is opening
  another build.
- `the command is still being opened`: it has taken more than 120 seconds.
  It goes on, and `retrace ctl wait` waits for it.

### hello and windows

`retrace ctl hello` says which window answers: its process, its title, its
version of retrace, and whether a build is open in it. `retrace ctl windows`
lists every window that can be driven. Neither is something that a program did
to a window, and the strip of the window does not say that it was asked.

## A window that is not in view

A window that is covered by another window, or minimized, is not drawn. No
press, key or text reaches it then, and what it shows does not change. It
still answers:

- `state` says `"hidden": true`.
- `look` lists what the window last drew, and says so on its first line.
- `select`, `show`, `point` and `unpoint` are done. What they changed shows
  once the window is in view again.
- `hello` and `windows` answer as ever. `wait` answers if the window is at
  rest.
- `shot` writes a picture, with what the commands above changed in it.

`click`, `hover`, `type`, `key`, `open`, a `wait` for words and a `wait` for a
window that is still at work are not done. The answer comes at once, and says
that the window is covered or minimized: ask the person to bring it to the
front.

Not every desktop says that a window is covered. Where it does not, the
window is drawn, and does everything.

## What the window refuses

While the window carries out a click, a key or anything else that acts on it,
and for two seconds after, it is in the program's hands. `click`, `hover`,
`type`, `key`, `open`, `select` and `show` act on it. Until then it does none
of these, whatever led to them:

- start a run of a command;
- remove anything from the local cache at a press: one build, all of them, or
  what is over the limit;
- show a file dialog, or save a file;
- save the Preferences, which writes the settings file and changes what
  retrace does from then on;
- copy to the clipboard;
- open a link;
- ask the record of commands for commands that ran elsewhere;
- fetch the event log of a command that has none on this machine;
- look a command up where it ran.

The press itself still happens, so the command is done. The answer says what
the window would not do, and so does the window, where the result would have
shown:

```
$ retrace ctl click "Copy record JSON"
pressed button “Copy record JSON”
refused: A program is driving this window, and only a person may have it copy to the clipboard.
```

An `open` that would take a fetch is the one exception: it is not done, as
"open" above says.

The person at the window is refused in those two seconds too, and the strip
says to do it again in a moment. What the person is refused while a command
of a program's is being carried out is in the answer to that command as well,
on a line that starts with `refused:`. An `open` can be carried out for as
long as two minutes.

While a program is at the window, the strip says `A program is driving this
window`, and what it last did. Once the window is out of the program's hands
and has nothing more of a program's to do, the strip says that a program drove
the window, and what it did last.

## A worked example

To show someone the slowest step of a build's critical path, start with no
popup in the way and open the build. `open` answers once the build is on
screen, with what `state` answers. A line of three dots stands for lines that
are left out here:

```
$ retrace ctl key shift+escape
pressed shift+escape
$ retrace ctl open /home/me/logs/build.pb.zst
{
  "at_rest": true,
  "command": {
    "actions": 11,
    "id": "aaaa-bbbb",
    "seconds": 5.85,
    ...
  },
  ...
  "showing": "command",
  "windows": []
}
```

Open the critical path, which is the longest chain of actions that each had to
wait for the one before, and read how long it is:

```
$ retrace ctl click "Critical path"
pressed button “Critical path”
$ retrace ctl look --in="Critical Path" --find=steps
window “retrace — aaaa-bbbb — root//cli:buck2” 1450x900
  @18 label “9 steps · 5.8 s dependency-model duration”
  @19 label “Top 5 steps individually save 5.1 s; simulating all 5 together saves 4.8 s — they overlap.”
```

Select the step that took longest. The window opens its details over the
timeline, so close the popups, and then leave a note at the action's bar:

```
$ retrace ctl select buck2_build_api
selected root//app/buck2_build_api:buck2_build_api (rustc link deps/libbuck2_build_api.rlib), which starts at 0.100 s and takes 1.500 s
$ retrace ctl key shift+escape
pressed shift+escape
$ retrace ctl point @selection "The slowest step: 1.5 s of the 5.8 s."
left a note at the selected action
```

Then check what the person now sees:

```
$ retrace ctl state
{
  "at_rest": true,
  "command": {
    "actions": 11,
    "id": "aaaa-bbbb",
    "seconds": 5.85,
    ...
  },
  "find": "",
  "hidden": false,
  "in_view": {
    "from_s": 0.0,
    "to_s": 5.580753
  },
  "notes": [
    {
      "at": "the selected action",
      "note": "The slowest step: 1.5 s of the 5.8 s."
    }
  ],
  "selected": {
    "action": "root//app/buck2_build_api:buck2_build_api (rustc link deps/libbuck2_build_api.rlib)",
    "seconds": 1.5,
    "starts_at_s": 0.1
  },
  "showing": "command",
  "windows": []
}
```

## Reading a build without the window

Which step is the slowest is not something to read off the window. Every
analysis that the window shows is also printed as JSON, and that needs no
window at all:

```
retrace build.pb.zst --json=overview,critical-path --compact
```

`retrace --help` lists the topics. Work out what to show from the JSON, and
use the window to show it.

## How long, how many, how much

- The window does one thing at a time. A command that the window has not
  carried out within 14 seconds is given up, and what is left of it is not
  done: a press never happens long after it was asked for. A `wait` has its
  own seconds on top of the 14, and an `open` has 134 seconds.
- A `retrace ctl` that is stopped before its answer comes gives up what is
  left of its command, within a moment. The window goes on to what is asked
  next.
- A window is in a program's hands for two seconds after the program last
  acted on it.
- `look` lists 200 parts unless `--max` says otherwise.
- A window keeps 8 notes, and a note is cut at 300 characters.
- `wait` waits 30 seconds unless told otherwise, and 120 at most.
- What a command asks of the window, the text to type or the note included,
  is 64 KiB at most. More is not done: `the request is longer than 65536
  bytes`.
- How large the answer to `shot` is: see "shot".

## What can go wrong

No window is found, or it does not answer. `retrace ctl` says these itself:

- `no window can be driven: none listens in`, and the directory that it
  looked in. No retrace window was started with `--control`; or **Stop it**
  was pressed in the one that was, or it was closed; or the window and the
  program do not agree on where the sockets are, which "Where the window
  listens" says how to tell and to mend.
- `2 windows can be driven: name one with --window=PID`, and the windows.
- `no window of process 41234 can be driven`: `retrace ctl windows` lists the
  ones that can.
- `the window did not answer in 15 seconds: it is busy with what another
  program asked, or its process is stopped`. A window answers one program at
  a time, and another program's `wait` or `open` can take minutes. Ask again
  later. `retrace ctl windows` lists such a window as one that does not
  answer.
- `the window did not answer in time: it is busy, or it is stopped`: the
  window took the command and did not get to the end of it in time. It is at
  something that takes long, or it is not being drawn: see "shot".
- `is open to other users`, `belongs to another user`, `is listened on by
  another user`, `there is no place for the sockets of windows`: the
  directory of the sockets is not yours alone, or the environment names none.
  See "Where the window listens".

The window no longer listens:

- `“Stop it” was pressed at the window: no program can drive it any more`: by
  the person, or by a program. Only a new window, started with `--control`,
  can be driven.
- `the window was closed`.

The part that was named is not found:

- `no part says`: look for what the window has.
- `2 parts say`: the words fit more than one part. Use a reference, or tell
  the parts apart as "Name a part" says.
- `is not a reference that look has given: look first`.
- `is no longer there: look again`: the reference is to a part that is gone,
  as a part of a popup is once the popup is closed. `and is now`, with another
  part: another part has taken its place.
- `no popup is titled`: `--in` names a popup that is not open. The answer
  lists the ones that are.
- `is not a kind of part`: `--role` takes a kind as `look` prints it.
- `is not inside the window`: a place, or a part that is scrolled or moved
  out of the window, has nothing to press, and takes no note.
- `no action is selected, or the selected action is not on the timeline now`:
  `@selection` needs one. Select it, or bring it into view with `show`.

The part takes no number, or not that one:

- `is not a number box or a slider`: `set` gives a number to one of those.
- `takes no number from a program`: the part takes its number only from the
  pointer.
- `is outside that`: the number is not one that the part takes. The answer
  says what it takes.

The window could not do it now:

- `is disabled: it takes no press now`, or `it takes no number now`.
- `the window is covered by another window or minimized`: see "A window that
  is not in view".
- `the person at the window is holding a button of the mouse down, and a
  program's presses and keys wait for that: ask again once it is up`. Nothing
  of a program's goes into the window while the person presses something, and
  this command waited for that until its time was up.
- `it took too long: the window may have stopped drawing`: the command was
  under way when its time was up. What was left of it was not done.
- `the time is up`: what a `wait` waited for did not come.
- A line that starts with `refused:`: the window did what was asked, and would
  not do what that led to. "What the window refuses" has the list.

A reference that has gone stale fails like this:

```
$ retrace ctl click @21
not done: @21 was button “Simulate: admission waits removed”, and is no longer there: look again
```

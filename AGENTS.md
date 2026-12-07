# Buck2

## Diff summaries

Keep the top of the Phabricator `Summary` field to 150 words or fewer. State
the problem and how the diff fixes it so the summary stands alone for reviewers
skimming the diff list, and do not retell the implementation change by change.
Additional writing below the summary is optional, and most diffs should not
need it. When you have no extra section, write plain paragraphs with no
heading.

When you add optional details, format the `Summary` field like this:

```text
**Summary:**
State the problem and how this diff fixes it in 150 words or fewer.

**Extra:**
Put optional details here. This section has no word limit.
```

An automated internal check enforces the 150-word limit on the `Summary` field
with these exact rules:

- **Word counting:** The check counts every whitespace-separated non-empty
  token before the `**Extra:**` stop line (including prose under any Open
  source section headers below), so URLs, inline code, bullet dashes, and
  standalone punctuation each count as one word. A diff fails the check at
  token 151.
- **Stop line:** Only a line starting at column 0 with the literal text
  `**Extra:**` (including the asterisks, on line 2 or later) ends the count.
  Plain `Extra:`, `**Extra**:`, indented `**Extra:**`, Markdown headings
  (`## Extra`), other labels (`**Details:**`), horizontal rules (`---`), and
  `**Extra:**` on line 1 do not end the count.
- **Skipped labels:** The check does not count one leading `**Summary:**` (or
  `Summary:`) token or line-start section headers that the OSS exporter strips
  (such as `Internal:` and `Facebook:`).

## Open source

Diff titles and `Summary` fields are exported to OSS by default. Keep anything
that must not leave Meta out of the diff title and out of public prose.

Put plain `Internal:` or `Facebook:` at the start of a line (no bold asterisks,
backticks, bullets, or `#`) wherever internal text begins, whether in the top
summary or inside `**Extra:**`. Everything from that line until the next
commit-message section header is stripped on export, and any internal text
before `**Extra:**` still counts toward the 150-word limit. Because `**Extra:**`
and `**Summary:**` are not commit-message section headers, `**Extra:**` neither
hides public text nor ends an `Internal:` or `Facebook:` section above it. Do
not write plain `Summary:` inside an internal section (even in a code block),
because the exporter treats it as a new public summary section.

## Writing documentation

Write documentation to prevent confusion and bugs for future readers, human or
AI. Document what an API does, not how it is implemented, and omit what is
obvious. Never document the past. Place each note where the contributor it
helps will most likely see it. Do not invent confusion that cannot occur.

Full guidelines: [writing.md](docs/developers/.llms/writing.md).

## Code quality

Leave the code better than found, but stay thoughtful. Prototypes are not held
to the same standards, and blind refactoring has tradeoffs. After fixing a bug,
prefer preventing its return structurally, then a regression test, then a
comment, and only do what would actually help. Tell the user when refactoring
must come first.

Full guidelines: [code_quality.md](docs/developers/.llms/code_quality.md).

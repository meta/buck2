# Buck2

## Diff summaries

Keep the top of the Phabricator `Summary` field to 150 words or fewer. Make the
problem, any applicable business need or impact, and how the diff addresses
them clear on their own for reviewers skimming the diff list, rather than
retelling the implementation change by change. Additional writing below the
summary is optional, and most diffs should not need it. When you have no extra
section, write plain paragraphs with no heading.

When you add optional details, format the `Summary` field like this:

```text
**Summary:**
State the problem, any applicable business need or impact, and how this diff
addresses them in 150 words or fewer.

---

**Extra:**
Put optional details here. This section has no word limit.
```

For example:

```text
**Summary:**
Anon targets carry a 128-bit content hash as their identity, but still feed
only 64 bits when hashed into another anon target or BXL key. Feed all 128
bits into outer hashes so nested anon target identities have the same
collision resistance.

Output paths and displayed hashes stay at 64 bits so existing values do not
change. Anon targets that reference another anon target or BXL key will get
a new hash and new output paths once.

---

**Extra:**
`BaseDeferredKeyDyn::strong_hash` now returns `StrongHash128` instead of a
truncated 64-bit hash, and `AnonTarget` feeds all 128 bits. `StrongHash128`
orders by bytes, preserving the existing `BaseDeferredKey` ordering unless
two keys share their first 64 bits.

Output paths, `Display`, event protos, `buck2 debug anon-targets`, and BXL
incremental state keys keep using `prefix64()`.
```

An automated internal check enforces the 150-word limit on the `Summary` field
with these exact rules:

- **Word counting:** The check counts every whitespace-separated non-empty
  token before the `**Extra:**` stop line (including prose under any Open
  source section headers below), so URLs, inline code, bullet dashes, the `---`
  divider, and standalone punctuation each count as one word. A diff fails the
  check at token 151.
- **Stop line:** Only a line starting at column 0 with the literal text
  `**Extra:**` (including the asterisks, on line 2 or later) ends the count.
  Plain `Extra:`, `**Extra**:`, indented `**Extra:**`, Markdown headings
  (`## Extra`), other labels (`**Details:**`), a standalone `---` divider
  without `**Extra:**`, and `**Extra:**` on line 1 do not end the count.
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

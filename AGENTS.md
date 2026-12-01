# Buck2

## Diff summaries

Keep the diff Summary to 150 words or less, stating the problem and how the
diff fixes it. It must stand alone for reviewers skimming the diff list, and
it should not retell the implementation change by change. Additional writing
below is allowed but optional, and most diffs should not need it. When you do
add more, label the top section **Summary:** and start the rest on a new line
with **Extra:**, so readers can tell the two apart.

## Open source

Diff summaries are exported to OSS by default. Keep anything that must not
leave Meta under a `Facebook:` section in the diff summary. A summary under
`Facebook:` is still limited to 150 words; put longer internal-only writing
under **Extra:**.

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

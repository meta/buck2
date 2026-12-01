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

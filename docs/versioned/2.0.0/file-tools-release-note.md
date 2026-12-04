# File calls and shell output

The `layerfs` command now prints text by default, including when stdout
is piped or redirected. Scripts that parse a result or a refusal must pass
`--json` on the LayerFS call. Existing `--text` flags can stay in place.
Node and Python still return structured values.

- `file read` numbers lines in the CLI and reads to EOF or the 48 KiB
  reply budget. A continuation gives the next line and its saved Commit.
- `file grep` treats its pattern as a regular expression. Add `--fixed`
  to migrate literal searches. You can search several paths, include
  surrounding lines, list matching files, or count matches per file.
- `file edit` accepts repeated replacement pairs in one Commit.
  `file apply --patch` accepts a unified text diff. Writes create missing
  parent directories. Edits and patches return the full head and a bounded
  per-operation change preview.
- In structured `workspace exec` answers, empty `stdout` and `stderr`
  are empty strings. The CLI's default text writes the captured streams
  to stdout and stderr and preserves the command's exit code. Streams
  above 1 MiB return their tails and a spill-file notice. Use `--stream`
  for live, complete output without a final record.

See the [file calls and shell switches](calls.md).

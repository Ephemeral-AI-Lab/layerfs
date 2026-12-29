# docs

The code is right and the text is wrong or missing. If the text promises
something the code does not do, it is [`fix`](fix.md).

## Documentation only

A pull request that changes only documentation (Markdown files, such as
`AGENTS.md` and skill pages, and the pictures they show; a skill's script
is code) needs no issue, tag, evidence, trailers or agent review.

1. Fork a LayerFS Branch and edit it with `layerfs file`. Never create or
   use Git worktrees. If a skill or its mirror changed, run
   `python3 tools/sync_skill_formats.py --check` in the Sandbox Workspace.
2. Open the pull request with the `Tier:` line first, as every pull request
   ([review policy](https://github.com/Ephemeral-AI-Lab/layerfs/blob/main/docs/policy/code-review.md#recording-the-tier)),
   and `Docs only` on the line after it.
3. Say what was wrong, and where the right answer comes from: the source,
   a test, or a command and its output.

`evidence.py check` passes it without a block once every changed path is
documentation. One other file, and the whole flow applies.

Owner-only documents (every `AGENTS.md`, `docs/policy/`) still need the
owner's approval, as the review policy says.

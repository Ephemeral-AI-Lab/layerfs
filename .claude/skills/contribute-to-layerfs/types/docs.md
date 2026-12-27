# {docs}

The code is right and the text is wrong or missing. If the text promises
something the code does not do, it is [{correctness}](correctness.md).

## Documentation only

A pull request that changes only documentation (Markdown files, such as
`AGENTS.md` and skill pages, and the pictures they show; a skill's script
is code) needs no issue, no work inside LayerFS, no tag, no evidence, no
trailers and no agent review.

1. Edit it in a git checkout.
2. Open the pull request with the `Tier:` line first, as every pull request
   ([review policy](https://github.com/Ephemeral-AI-Lab/layerfs/blob/main/docs/policy/code-review.md#recording-the-tier)),
   and `Docs only` on the line after it.
3. Say what was wrong, and where the right answer comes from: the source,
   a test, or a command and its output.

`evidence.py check` passes it without a block once every changed path is
documentation. One other file, and the whole flow applies.

Owner-only documents (every `AGENTS.md`, `docs/policy/`) still need the
owner's approval, as the review policy says.

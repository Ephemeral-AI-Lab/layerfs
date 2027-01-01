# setting

Build, tests, tools, dependencies or repository settings.

## Before coding

A new dependency is a [`feat`](feat.md). Updating one that is already there
belongs here.

## Bring

| What | Detail |
| --- | --- |
| a run of the build, test or tool it changes | under the tag, as a final check |
| what changes for contributors, and how to undo it | in the [before and after table](../templates/pr-body.md), with a [diagram](../guides/diagrams.md) of the steps |
| proof that a changed check can still fail | break something on purpose, and show that it is caught |

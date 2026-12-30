# feat

LayerFS cannot do this yet: a new capability, public call, CLI option,
backend, platform or dependency.

## Before coding

- **Open the issue and wait.** Build nothing until a maintainer posts an
  `Implementation approval` on it, then stay within the approved scope. The
  owner approves it when it adds something [public](../guides/public-changes.md) or a new dependency
  ([issue](../contribute/issue.md#a-feature)).
- **Start from the user's problem,** with an example of how they would use
  it. The design comes second.

## Bring

Beside what [every change brings](../SKILL.md#pick-the-type):

| What | Detail |
| --- | --- |
| tests for normal use, a refusal, and a failure halfway | what is left behind after the failure is part of the test; keep to the [test time](../guides/tests.md) |
| an example with real output | [type block](../templates/pr-block/feat.md) |
| one architecture [diagram](../guides/diagrams.md) | where the new part sits |
| in the `layerfs` repository, a patch entry in `HISTORY.md` | one concise line under `New feature log` recording the feature and where it lives |
| what a [public change](../guides/public-changes.md) brings | when it adds a command, call, option, field or error code; the docs are part of it |

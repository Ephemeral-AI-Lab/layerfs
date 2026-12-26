# {feat}

LayerFS cannot do this yet: a new capability, public call, CLI option,
backend, platform or dependency.

## Before coding

- **Open the issue and wait.** Build nothing until a maintainer posts an
  `Implementation approval` on it (the owner too, for a new dependency), then stay within the approved scope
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
| the docs of the new call or option | in the same pull request |

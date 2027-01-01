# Experiments

What was measured before a default in this skill was chosen, why it was
chosen, and what the measurement taught. Read the experiment behind a
default before changing it; add one when you measure a new choice.

| Experiment | Question | Decision | Applied in |
| --- | --- | --- | --- |
| [Rust, two Stores, one script](rust-two-stores.md) (2026-12-25) | How should several agents on several machines share a Rust build? | one saved build of `main`, `incremental/` on the Sandbox's disk; tasks build only the tests they run; one builder saves `main` and runs every test; no fixed cadence | [Rust example](../examples/rust-layerfs.md) |
| [Build Save reuse](build-save-reuse.md) (2026-12-21) | How often should the `main` build be saved, and should a task save its build between rounds? | (replaced 2026-12-25 by the row above) save the `main` build at most once a day; a task never saves, it keeps its build mount through its rounds and discards it once | [SKILL Defaults](../SKILL.md#defaults), [The main build](../examples/rust-layerfs.md#the-builder), [A task's build](../examples/rust-layerfs.md#a-task), [Save or discard](../examples/rust-layerfs.md#a-task), [setup](../references/setup.md#1-decide) |
| [Rust build shape](rust-build-shape.md) (2026-12-13) | How to keep a large Rust workspace's build warm and small: one Store or two; prune test executables, keep them, or keep them stripped? | two Stores; one stripped `main` build with test executables, saved whenever `main` moves; task builds discard | [setup](../references/setup.md#1-decide), [Rust example](../examples/rust-layerfs.md) |
| [Share main's build](share-main-build.md) (2026-12-12) | Does building a piece over a build of `main` save time? | merge the piece onto `main`, build over the shared build | [Rust example](../examples/rust-layerfs.md#a-task) |

## An experiment page

| Section | What it holds |
| --- | --- |
| Question | the choice being made, in one sentence |
| Environment | machine size, image, LayerFS commit, project and its size; never a host name, address, password path or other machine detail |
| Settings | one row per arm, with exactly what differs |
| Results | one table; every number measured, with its cache state: `cold`, `warm` (after a build in the same mount), `fresh` (a new mount of a saved build) |
| Decision | what was chosen and why; when each alternative wins |
| Reflection | estimates against measurements, and mistakes in the method |
| Lessons for the skill | one row per lesson: the skill change it asks for and its status (`to do`, `done (#PR)`) |

Rules, from the [measurement workflow](https://github.com/Ephemeral-AI-Lab/layerfs/blob/main/docs/policy/agent-measurement-policy.md):

- One sample per case; keep failed and invalid runs, with the reason.
- A run that differs from its baseline in anything but the change measures
  that difference: mark it invalid and run it again.
- Mark every number measured or estimated. Measure the number a decision
  rests on before writing the rule; for storage on a Store, that is a
  measured second save, not size times compression.

---
name: layerfs-recursive-development
description: Use when developing a code project inside LayerFS (recursive development, including LayerFS itself): a host agent that works through the `layerfs` command, Branches as worktrees, file calls for source, Sandboxes for builds and tests, and build output, dependencies and caches kept in the Store. Activates on choosing a project layout for Rust or Node, work on LayerFS, dsh-layerfs or both, splitting a task between several agents, where `target/`, `node_modules` and caches go, keeping forks warm, syncing a project with GitHub, running builds in a Sandbox or on a host mount, keeping Store growth and memory in check, and recreating a Sandbox lost to a Docker restart.
---

# Recursive development: building projects inside LayerFS

> **Status:** Current general guide. A pointer: the skill itself lives in
> [docs/recursive_development/](../../../docs/recursive_development/SKILL.md),
> so the documentation and this skill stay one text.

Read [SKILL.md](../../../docs/recursive_development/SKILL.md) first (the
pieces, the layout per stack and the rules), then the reference for the work:

| Page | When |
| --- | --- |
| [setup.md](../../../docs/recursive_development/references/postgresql/setup.md) | Setting up a PostgreSQL Store shared by a macOS host and Docker |
| [rust.md](../../../docs/recursive_development/references/postgresql/rust.md) | Rust: source and build output, Sandbox and macOS loops, two agents on one Branch |
| [node.md](../../../docs/recursive_development/references/postgresql/node.md) | Node: one project with `node_modules` and `/.lww`; build output stays out of Commits |
| [workflow.md](../../../docs/recursive_development/references/postgresql/workflow.md) | Syncing with GitHub, delivering, privileged tests, Store health, a lost Sandbox, measured times |
| [multi-repo.md](../../../docs/recursive_development/references/postgresql/multi-repo.md) | LayerFS and dsh-layerfs together, several agents |

# Post 4 (English): Quarry v4

> **Status:** Release candidate for LayerFS 2.0.0. Draft X post, not yet posted.

An X article (long form) on the
[Quarry v4 use case](../../use_case/quarry_v4/README.md): coordination, Sandbox,
Workspace and, above all, storage. Every number is that record's.
[Chinese](4-quarry-v4-zh.md).

```text
Here is a use case we build to demonstrate LayerFS: eleven agents, one Store, three hours, one SQL engine.

LayerFS is open source at github.com/Ephemeral-AI-Lab/layerfs. In Quarry v4, one Claude lead and ten Claude subagents extended Strata, a SQLite-compatible SQL engine in Rust, with WAL, triggers, foreign keys, window functions, JSON, a cost-based planner, an external sorter and a sqlite3-compatible shell, in 2 hours 56 minutes. No git worktrees: every agent worked only through layerfs calls.

Coordination: the lead set the goal, and nine workers each took a feature, forked their own Branch and published to main themselves, often changing the same crates at once. 30 publishes landed. 6 were refused because main had moved since the worker last looked: the race was caught at publish time, and nothing was overwritten.

Sandbox: all eleven agents shared one Docker Sandbox, with up to nine cargo builds running in it at once. Twice during the run, we swapped the LayerFS runtime under them; every mount closed, every agent mounted again, and no committed work was lost.

Workspace: each build ran in its own Workspace, a full working tree that mounting does not copy. A source tree mounted in 13 ms at the median, a build tree of up to 1.25 GB in 11 ms, and every call but running a command took 10 ms.

Storage, the part we are proudest of: every Branch and every Commit is kept. 1,901 Commits on 197 Branches, most of them carrying a full cargo target folder, add up to 79.3 GB of file trees, and the Store file is 4.78 GB, 16.6 times smaller.
- 1,117 source Commits stored 2.4 MB of new data: about 2 KB a Commit.
- 73 kept builds, 41.7 GB of build trees, stored in 3.96 GB.
- Forking a Branch holding 0.81 GB of build output added 0 bytes.

The full record: github.com/Ephemeral-AI-Lab/layerfs/tree/main/docs/use_case/quarry_v4
```

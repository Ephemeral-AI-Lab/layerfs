# PROJECT.md: the decisions this project runs on

> **Status:** Current general guide. Template: fill this in at setup and
> Commit it on a `setup` Branch, or put it in the source folder before
> `project init`. Change an answer with a reviewed Commit, never in the
> background. A value in `<angle brackets>` is a placeholder; nothing here
> is a rule the user did not choose.

## What this is

The decision record for `<store>/<project>`: the answers to
[the setup checklist](../references/setup.md), so every agent starts from
the same choices.

## The project

| | |
| --- | --- |
| Project | `<store>/<project>` |
| Imported from | `<upstream URL or folder>` on `<date>` |
| Store | `<name>`: `<sqlite on machine M>` / `<PostgreSQL URL>` |
| Machines attached | `<machine>`: `<what it does>` |
| Sandbox | `<name>` on `<machine>`, image `<image>`, `<K>` Workspaces |
| Host mount | `<git and the pull request>` / `<a check that needs this host's platform>` (`--host --path <folder>`); edits use `file` calls and builds run in the Sandbox |
| Who decides | `<person>`: upgrades, removals, compaction, backups |

## The build profile

| Question | Answer |
| --- | --- |
| Slow part | `<installing dependencies>` / `<building>` / `<neither>` |
| Measured | cold install `<time>`; cold build `<time>`; on `<date>`, `<source>` |
| Dependencies | `<committed>` / `<installed per mount from a cache>` |
| Build output | `<rebuilt per mount and discarded>` / `<kept on Branch <branch> of <store>/<project>-target>` |
| Freshness | `<content hash: nothing extra>` / `<file times: touch changed paths>` / `<manifest of the tool's own times>` |
| Platform | `<Sandbox on machine M (docker by default)>` / `<host mount>`: `<why the host's platform is needed>` |
| Never committed | `<paths>` |
| Merge rules | `/.lww`: `<patterns>` |

## Budgets, as measured

| Machine | Processors | Memory | Free disk | Measured on |
| --- | --- | --- | --- | --- |
| `<machine>` | `<n>` | `<GiB>` | `<GiB>` | `<date>` |

| Number | Value | Source and date |
| --- | --- | --- |
| Store daemon per Sandbox | `<90–270 MB>` | #887, 2026-12-02 |
| Builds at once | `<n>`, set by free memory | measured `<date>` |
| Cold install / cold build | `<time>` / `<time>` | measured `<date>` |

## Callers

`<agent>_<session id>`; a fork adds `_fork_<name>`, a subagent
`_agent_<name>`, a side question `_btw`. A brief names each piece's caller.

## Commands that work here

```text
layerfs project get <store>/<project>
layerfs branch fork <store>/<project> <task> main
layerfs workspace mount <store>/<project> <task> --sandbox <sandbox> --name <agent>-src
layerfs workspace exec <sandbox>:<agent>-src '<build and test>' --stream
layerfs workspace unmount <sandbox>:<agent>-src --discard
```

`--discard` drops what the build made. Commit (`workspace commit`) only when
the profile keeps the output.

## Filled example: LayerFS in the lab

Answering the same checklist for LayerFS itself (#350, 2026-12-08/09):

| Question | Answer |
| --- | --- |
| Slow part | build output: the test target is about 28 GB; a cold build over 7 minutes |
| Dependencies | the package cache in the Sandbox home, rebuilt when the Sandbox is recreated: 373 MB, 13 s |
| Build output | a build Branch per builder in its own project, one writer, Workspaces named after the build Branch; a separate build Store in the lab |
| Freshness | the tool compares file times; a manifest of the tool's own times took a task from 4 min 11 s to 1.2 s |
| Platform | Linux in a Docker Sandbox; a macOS host mount only for a check that needs macOS |
| What stays warm | the build Branch, pruned by listing (46.6 GB of 75 freed once) |
| Who decides | the owner: upgrades, Branch removal, compaction, backups |

That record reproduced what the lab's own guide said, with dates.

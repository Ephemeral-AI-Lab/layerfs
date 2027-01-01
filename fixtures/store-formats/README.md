# Store-format fixtures (#804)

Stores written by a real LayerFS build, for the `layerfs store upgrade` steps
to be tested against. Never faked from a current Store.

Each format has a folder `<engine>/v<schema>/`. The folder itself holds the
Store as a real build wrote it. Its subfolders are the other variants
(`5-upgraded`, `5-appended`, `6-upgraded`, `7-upgraded`): Stores that the
steps of an earlier build upgraded, whose columns stand in another order than
a new Store's.

- `sqlite/v5/store.sqlite`: SQLite schema 5 (`PRAGMA user_version` 102), the
  latest format and the one LayerFS 2.0.0 and 2.0.1 write. A new Store,
  written by a build of commit `c4dda4357882` on Linux arm64 with
  `tools/store_format.py capture --host-workspace`.
- `sqlite/v5/5-upgraded/store.sqlite`: a schema-2 Store that earlier builds'
  own `upgrade_sqlite` brought to schemas 3, 4 and 5.
- `sqlite/v5/5-appended/store.sqlite`: the same from a schema-2 Store whose
  position columns an open had appended to the ends of their tables.
- `postgresql/v6/store.sql`: PostgreSQL schema 6, the format LayerFS 2.0.0
  wrote, a plain `pg_dump` of the Store's schema `layerfs` from the build its
  manifest's `old_build` names; restore it into a fresh database with
  `psql -v ON_ERROR_STOP=1 -f store.sql` (no roles or extensions needed).
- `postgresql/v6/6-upgraded/store.sql`: a schema-3 Store that the steps of an
  earlier build brought to schemas 4, 5 and 6; the manifest's `upgraded`
  names the source and the upgrading commit.
- `postgresql/v7/store.sql`: PostgreSQL schema 7 (#389), written by the
  schema-7 build (commit `148ffdd936b9`, linux-x86_64, Docker machine) with
  `tools/store_format.py capture`, dumped the same way.
- `postgresql/v7/7-upgraded/store.sql`: `postgresql/v6/6-upgraded/store.sql`
  brought to schema 7 by commit `148ffdd936b9`'s own `upgrade_postgresql`
  (`capture-upgraded`).
- `manifest.json` beside each: the build's answers at capture (every
  Branch's Commits and every file at its head, with sha256), the scenario
  seed, and `notes` on anything the capture had to do differently. An
  upgraded variant's manifest also has `upgraded`: the source fixture and its
  sha256, the upgrading commit and the upgrade's report.

Builds: each manifest names its own. The first Stores came from runtime
`2.0.0-3f9c8e680bca` (commit `dcd0fa2c301b`) by `tools/store_format.py
capture`; an upgraded variant comes from `tools/store_format.py
capture-upgraded`, which builds one commit's `layerfs-persistence` upgrade and
runs it on an older frozen fixture. `sqlite/v5/5-upgraded` and `5-appended`
were captured with upstream commit `3d238328d28d`, the last one with the
SQLite steps. There is no fixture of PostgreSQL schema 8 yet: capture one, new
and upgraded, before the next PostgreSQL format change.

The fixtures of SQLite schemas 2 to 4 and PostgreSQL schemas 3 to 5 are gone
with their steps: only builds before LayerFS 2.0.0 wrote those formats (the
pre-release 2.0.0-rc.2 wrote SQLite 3 and PostgreSQL 4). The Store page
(`docs/architecture/engine/store/README.md`) names an earlier release that
upgrades them. The manifests above still name them as sources.

These files are frozen: never edit them. `SHA256SUMS` lists their hashes and
the frozen guard (`python3 tools/store_format.py verify-hashes`) checks it. A
new format adds a new folder (`tools/store_format.py new-step`).

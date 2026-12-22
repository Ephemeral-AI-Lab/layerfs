# Store-format fixtures (#804)

Stores written by a real LayerFS build, for the `layerfs store upgrade` steps
to be tested against. Never faked from a current Store.

Each format has a folder `<engine>/v<schema>/`. The folder itself holds the
Store as a real build wrote it. Its subfolders are the other variants the
upgrade step's coverage guard asks for (`3-upgraded`, `4-upgraded` to
`7-upgraded`, `d-appended`).

- `sqlite/v2/store.sqlite`: SQLite schema 2 (`PRAGMA user_version` 42), the
  closed file the old build's `store move <store> native` left.
  `sqlite/v2/d-appended/` is the same scenario with one more Commit appended.
- `sqlite/v3/store.sqlite`: SQLite schema 3 (`user_version` 62), written by
  a schema-3 build on the macOS host, the closed file its Store daemon left.
- `sqlite/v3/3-upgraded/store.sqlite`: `sqlite/v2/store.sqlite` brought to
  schema 3 by that same build's own `upgrade_sqlite`.
- `postgresql/v3/store.sql`: PostgreSQL schema 3, a plain `pg_dump` of the
  Store's schema `layerfs`; restore it into a fresh database with
  `psql -v ON_ERROR_STOP=1 -f store.sql` (no roles or extensions needed).
- `postgresql/v4/store.sql`: PostgreSQL schema 4, written by the schema-4
  build, dumped the same way.
- `postgresql/v4/4-upgraded/store.sql`: `postgresql/v3/store.sql` brought to
  schema 4 by that build's own `upgrade_postgresql`.
- `postgresql/v5/store.sql`, `postgresql/v6/store.sql`: PostgreSQL schemas 5
  and 6, dumped the same way, from the builds their manifests' `old_build`
  names.
- `postgresql/v5/5-upgraded/store.sql`, `postgresql/v6/6-upgraded/store.sql`:
  `postgresql/v4/4-upgraded/store.sql` brought to schemas 5 and 6 by the
  upgrading commit each manifest's `upgraded.by` names.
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

Builds:

- schema 2 / PostgreSQL 3: runtime `2.0.0-3f9c8e680bca` (commit
  `dcd0fa2c301b`, features machine,postgresql,tls,sandbox-runtime), by
  `tools/store_format.py capture` with a Docker Sandbox.
- schema 3 / PostgreSQL 4: runtime `2.0.0-8b496adcfffe` (commit
  `deea82cbf8c1`), by `capture --host-workspace` (Store and Workspace on
  the macOS host; that build's worker refused a fresh Docker Sandbox). The
  upgraded variants come from `tools/store_format.py capture-upgraded`, which
  builds the same commit's `layerfs-persistence` upgrade and runs it on the
  older frozen fixture.

These files are frozen: never edit them. `SHA256SUMS` lists their hashes and
the frozen guard (`python3 tools/store_format.py verify-hashes`) checks it. A
new format adds a new folder (`tools/store_format.py new-step`).

# Mini benchmark

One script for each case and one result file for each issue, both from the
contributor. The script sets up, runs `main` and the change, measures and
writes the result. Copy
[the example](https://github.com/Ephemeral-AI-Lab/layerfs/blob/main/perf/example/read_small_files.py)
and change its case.

**Contents:** [When to run one](#when-to-run-one) · [The folder](#the-folder) · [The script](#the-script) · [Get the two builds](#get-the-two-builds) · [Where it runs](#where-it-runs) · [Counts](#counts) · [The environment](#the-environment) · [The result](#the-result) · [Keep it small](#keep-it-small)

## When to run one

- every `{perf}` change;
- any change that adds work for each file, line, entry or request, wherever it
  is;
- any change that touches a speed-sensitive path: the `perf` set in the
  review policy's
  [path sets](https://github.com/Ephemeral-AI-Lab/layerfs/blob/main/docs/policy/code-review.md#path-sets);
- never for `{docs}`.

It is a first check, not final proof. Add a 1 GB run when the change is to
Commit or storage speed, or when two of the three pairs are over a
[limit](../../maintain-layerfs/costs.md#limits).

## The folder

In the LayerFS repository, in the same pull request as the change:

```text
perf/
  example/read_small_files.py    copy this
  counts.py                      optional: names the counts of one step
  layerfs-1234/                  <repo>-<issue number>
    search.py                    one script per case
    save.py
    result.json                  one file for the issue; every script adds its case
```

## The script

In the example, only the part marked `THE CASE` is about the case. For most
issues that is all you change:

```python
CASE = "read_small_files"
GOAL = "time_ms"  # time_ms, cpu_ms, peak_memory_mb, idle_memory_mb or disk_kb
SIZES = {"small": 100, "large": 1000, "opposite": 1}
ITEM = "file"  # what SIZES counts

def setup(data, size):            # not measured: the files the project starts with
    for i in range(size):
        (data / f"f{i}.txt").write_text(f"file {i}\n")

def step(layerfs, mount, size):   # measured; returns what it read, no times or ids
    return [(mount / f"f{i}.txt").read_bytes() for i in range(size)]
```

`layerfs("file", "read", ...)` calls the build being measured. To measure a
save, end `step` with
`layerfs("workspace", "commit", "host:w", "-m", "save")`.

**The rest is yours to change** when the case needs it, and another language
is fine. Five things stay the same, so results can be compared:

1. It takes two builds, and the LayerFS Commits they were built from:
   `<script> <main's layerfs> <the change's layerfs> <main's Commit> <the change's Commit>`.
2. It runs three pairs, taking turns which build goes first, and reports the
   median. Decide this before starting, and never run again to get a better
   number.
3. It writes the [fields below](#the-result) to `result.json` and prints the
   table.
4. It checks that both builds answer the same and save the same files, and
   stops without a table when they do not.
5. It uses a throwaway LayerFS home and leaves nothing running. The daemon
   outlives its last mount, so the script has to stop it.

Say in the pull request what you changed in the measuring part. The reviewer
reads it and runs a copy of the script, so your `result.json` stays.

## Get the two builds

Export both trees next to each other, and build each one as the
[install guide](https://github.com/Ephemeral-AI-Lab/layerfs/blob/main/docs/install/README.md#2-clone-and-build)
says, with `--release`:

```bash
layerfs project export --caller <caller> <project> <scratch>/main --branch main
layerfs project export --caller <caller> <project> <scratch>/change --branch <task>
```

- **For NFS,** build on the Mac.
- **For FUSE,** build on Linux: a Linux computer, or a Rust container on the
  exported folder. Then copy `target/release/layerfs-daemon` to
  `target/bundle/linux-<arch>/`, where Linux looks for it.
- **Run the script from `<scratch>/change/perf`,** and put its result back
  with `layerfs file write <project> <task> /perf/<repo>-<n>/result.json`.

**Measure the noise first:** run the script with `main` as both builds. It
prints the table and writes nothing. A difference no larger than that is
neither a gain nor a cost. Give both tables in the pull request.

## Where it runs

| Mount | Runs on | Use it for |
| --- | --- | --- |
| FUSE | Docker, or a Linux computer | anything through a Linux mount |
| NFS | a Mac | changes to NFS or to Mac mounts |
| none | either | calls with no mount, such as `file read` |

- Compare only within one platform. Never compare FUSE with NFS.
- Code both mounts share runs with FUSE first; add NFS when the change can
  affect it.
- Without a Mac, write "NFS not measured". A maintainer with one runs it
  before the merge.

**NFS, on a Mac.** Each build has its `layerfs-daemon` beside it:

```bash
cd <scratch>/change
python3 perf/layerfs-1234/search.py <scratch>/main/target/release/layerfs target/release/layerfs <main's Commit> <the change's Commit>
```

**FUSE, in Docker:**

```bash
printf 'FROM rust:1.85.1-bookworm\nRUN apt-get update && apt-get install -y fuse3 && useradd -m -u %s bench\nUSER bench\n' "$(id -u)" | docker build -t layerfs-bench -
```

```bash
docker run --rm --network none --device /dev/fuse --cap-add SYS_ADMIN --security-opt apparmor=unconfined \
  -v /tmp -v <scratch>/main:/main:ro -v <scratch>/change:/change:ro -v <scratch>/change/perf:/perf layerfs-bench \
  python3 /perf/layerfs-1234/search.py /main/target/release/layerfs /change/target/release/layerfs <main's Commit> <the change's Commit>
```

`-v /tmp` matters: a Store cannot live on the container's own disk. The
mount also needs an ordinary user, never root.

## Counts

Time says that something is slow. Counts say why, and they barely change
from run to run. Every `{perf}` result shows the ones on its path:

| Count | What it is | Show it when |
| --- | --- | --- |
| `kernel_requests`, and by type | requests the kernel sent to LayerFS and waited for: `lookup`, `open`, `read` | the case uses a mount |
| `pg_round_trips` | times LayerFS waited for PostgreSQL | the Store is PostgreSQL |
| `pg_statements`, `pg_kb` | statements sent, and data that came back | the Store is PostgreSQL |
| `store_sqlite_statements`, `store_sqlite_write_commits` | statements and saved transactions in the Store | the Store is SQLite |
| `overlay_sqlite_statements`, `overlay_sqlite_commits` | the same, in the SQLite file that holds a mount's unsaved changes | the case writes through a mount |
| `..._full_scan_steps` | rows SQLite read without an index | it is not 0 |

**How to read them**

- **Divide by the items.** 200 files with 5,689 statements is 28 a file.
- **Use both sizes.** A count that grows with the input proves the Big O; one
  that should stay the same and does not is the finding.
- **Round trips and statements differ.** Many statements can share one round
  trip. On a remote Store the round trips cost the time, and a fast local
  database hides them.
- **Show the first and the second read apart.** The kernel keeps what it
  read: a second read of the same files sends no `read` at all.
- **Never compare FUSE counts with NFS counts.** They are different
  requests.

**How to take them**

The example script takes them just before and after the measured step, so
they cost it no time. By hand, [`perf/counts.py`](https://github.com/Ephemeral-AI-Lab/layerfs/blob/main/perf/counts.py)
says how in its first lines.

- Use a LayerFS home or Sandbox with no other mount in it. On a Mac, the
  numbers cover every NFS mount, so use no other one meanwhile.
- A step that writes includes its Commit. A step that only reads gets 1 round
  trip and 3 overlay statements from the counting itself.
- **Calls without a mount** log no counts. On PostgreSQL,
  take the statements from `pg_stat_statements` in the temporary container
  and write "round trips not measured".

## The environment

**Must:**

1. `main` and the change on the same machine, with the same settings.
2. Release builds of both.
3. A throwaway LayerFS home, never the person's own.
4. No other heavy work at the same time.

**Free to choose:** any recent Mac, Linux or WSL2 computer; any recent
Docker; SQLite unless the change affects PostgreSQL, which then runs in a
temporary container with a 10 ms delay. The example handles SQLite only: for
PostgreSQL, change `store create` to `store connect` with an empty database for
each run, and put both containers on one internal Docker network.

**A warning, not a stop:** a busy machine, little free disk, running on
battery.

## The result

Each pair of numbers is `[main, change]`: the median of the three, and for
`counts` the first run. These values are examples:

```json
{
  "main": "<LayerFS Commit>",
  "change": "<LayerFS Commit>",
  "cases": {
    "read_small_files": {
      "fuse": {
        "goal": "time_ms",
        "env": { "os": "...", "cpu": "arm64, 10 cores", "store": "sqlite", "warnings": [] },
        "large": {
          "files": 1000,
          "time_ms": [200.0, 90.0], "cpu_ms": [180.0, 80.0],
          "peak_memory_mb": [62.0, 63.0], "idle_memory_mb": [20.0, 20.0],
          "disk_kb": [0.0, 0.0],
          "pairs": { "time_ms": [[201.0, 90.0], [198.0, 92.0], [200.0, 89.0]] },
          "counts": { "kernel_requests": [4001, 2001] }
        }
      }
    }
  }
}
```

- **One entry for each mount:** `fuse` and `nfs` results of a case stand side
  by side.
- **`small` and `opposite`** have the same fields as `large`, and `pairs` holds
  the three pairs of every number.
- **CPU and memory are LayerFS's own processes,** not all of Docker or the
  whole Mac. CPU comes in steps of 10 ms, so read it at the large size.
  Peak memory is the highest since the daemon started, the mount included.
- **Disk is the Store file,** which grows in steps: read it at the large size
  too. With PostgreSQL, take it from the database.
- **`counts`** holds the [counts](#counts) on the path of the case.
- **Add what only this case needs,** such as p95 or MB per second.
- **It becomes public.** It holds no machine name, user name, folder path
  or database address.

When the pairs disagree on which build is better, the result is unclear: the
maintainer's one run, on a quiet machine, breaks the tie. Both results are kept.

## Keep it small

- Start from the example and keep its measuring part when you can. A longer
  script is fine with a reason.
- No new dependency and no data files: a script makes its own data, the
  same every time.
- **Time, after the builds:** aim for one minute a script. The example stops
  itself after two. All scripts of one issue together take five minutes at
  most; ask the owner before going over.
- **Pick sizes by time, not to impress.** A large size that takes about half
  a second on `main` is enough, because the counts already show the growth.
- **Three cases at most** for one issue. Choose the ones that decide it.
- **A 1 GB run is never in a script.** Run one pair by hand when the type
  page asks for it.
- Refused work leaves nothing behind: the folder merges with its change.
- `perf/` is never built, shipped, counted as production code or run by the
  tests.

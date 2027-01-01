# layerfs-project#472 mini benchmarks

Drafts for the three lifecycle cases in the issue. They are self-contained,
use the default Linux **namespaces** Sandbox runtime, and create a fresh LayerFS
home for every measured arm. They remove their Sandboxes and temporary homes
and stop only the worker/daemon processes belonging to those homes. No docker
machine or docker daemon is used.

## Machine and builds

Run on **vm14**, the Debian KVM host, directly as root. Namespaces Sandboxes
need this privileged environment; do not wrap the scripts in Docker. Keep other
heavy work off vm14.

The available main release build is:

```text
/root/layerfs-target-main-472/release/layerfs
/root/layerfs-target-main-472/release/layerfs-daemon
```

For a comparison run, use the corresponding change release build as the second
path. Each executable must keep its matching `layerfs-daemon` beside it. The
Store is SQLite on the default `linux-host` machine. Do not pass `--machine`:
Sandboxes then use the default namespaces runtime.

The scripts live on vm14 in `/root/perf-472/` and are Linux-only. vm14's `/tmp`
is tmpfs and cannot hold a SQLite Store shared with a namespaces Sandbox, so
the runs set `LAYERFS_BENCH_TMP=/root` to put each throwaway home on ext4.

## Noise first

Freeze the command lines and run **main against main before the comparison**.
That run prints the noise table and deliberately does not write `result.json`.
Do not rerun either measurement to select a better table. A change within the
main-vs-main noise is neither a gain nor a cost.

```bash
cd /root/perf-472
export LAYERFS_BENCH_TMP=/root
MAIN=/root/layerfs-target-main-472/release/layerfs
CHANGE=/path/to/change/release/layerfs
MAIN_COMMIT=<main-Commit>
CHANGE_COMMIT=<change-Commit>

for case in create_remove four_at_once remove_full; do
  python3 "$case.py" "$MAIN" "$MAIN"
done

for case in create_remove four_at_once remove_full; do
  python3 "$case.py" "$MAIN" "$CHANGE" "$MAIN_COMMIT" "$CHANGE_COMMIT"
done
```

Every comparison uses three pairs and alternates which build goes first. Each
script has a 120-second budget and writes only its own case in `result.json`.
Keep both the noise and comparison tables for the pull request.

## Case-specific measurements

- `create_remove.py`: separately times create, first mount, unmount, and
  remove at 1 and 10 cycles; reports per-cycle and total times, home/machine
  leftover files and bytes (including non-lock-file counts), and daemon/worker
  idle and peak RSS with 1 and 4 Workspaces plus worker RSS after the cycles.
  On `linux-host` the worker is the calling CLI process: worker idle/retained
  RSS is therefore 0 and worker peak is the direct CLI-child `ru_maxrss`.
- `four_at_once.py`: times each of four concurrent calls independently. It
  covers four Sandboxes through create/mount/write/Commit/unmount/remove and
  four Workspaces in one Sandbox through mount/write/Commit/unmount. p50 and
  p95 use all 12 individual call times per build; pair summaries and raw times
  remain in the result.
- `remove_full.py`: writes 200 MiB without a Commit, times `sandbox remove
  --force`, records overlay bytes before and after, then kills the recorded
  daemon and times the next mount. After the Sandbox is gone, an abandoned
  WAL is explicitly checkpointed before the harness's `disk_kb` comparison.
  It fails if Store bytes change and checks that the uncommitted file does
  not reappear.

The result records counts and bytes separately for the home's Sandbox records
and the machine's run folder. Only a Sandbox lock file is an acceptable
lifecycle leftover; Store files are not included in leftover scans.

## Delivered run (PR #1770)

Builds: main `f820e2f9957a6f5835f3954b286b69a0ca74f523` at
`/root/build-main-f820/target/release/layerfs`; the change head
`3f6f642f7f993af2ac16b394a6f09a414239c6f8` at
`/root/build-1732/target/release/layerfs`.

Beyond the two executables, each build needs its full bundle at
`<build>/target/bundle/linux-x86_64/`: `layerfs-daemon`,
`layerfs-sandbox-helper`, `sandbox-image.tar` and `runtime/` (the base
image and runtime layer were reused from the earlier sealed bundle; the
three binaries are each build's own).

Noise runs: all three cases main-vs-main succeeded first (create_remove
115 s, four_at_once 40 s, remove_full 82 s). The first comparison
create_remove failed on the main arm (a namespaces cgroup.kill survivor
flake, not reproducible on the diagnostic rerun); both the failure and the
successful diagnostic comparison are kept in the logs. `result.json`
holds all three delivered cases.

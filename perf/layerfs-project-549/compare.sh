#!/bin/bash
# Run inside a disposable FUSE test container with no other users or mounts.
set -euo pipefail
main=$(realpath "$1")
pr=$(realpath "$2")
# Each stage gets its own timeout. Keep directories in the disposable
# container. Never recurse through a mount if a test is interrupted.
work=$3
stage=$4
if [[ $stage == prepare ]]; then mkdir -m 700 "$work"; fi
cd "$work"
umask 077
sha256sum "$main" "$pr"
grep --version | head -1
uname -srmo
grep Cpus_allowed_list /proc/self/status
run() {
    SCAN549=$1 timeout -k 1 118 "$2" --ignored --exact first_scan::scan_probe --nocapture --test-threads=1
}
cold() {
    python3 - "$1" <<'PY'
import os, sys, pathlib, subprocess
p = pathlib.Path(sys.argv[1])
files = sorted(p.glob("*/*")) if p.is_dir() else [p]
assert len(files) == (43324 if p.is_dir() else 1)
for path in files:
    with path.open("rb") as f:
        os.fsync(f.fileno())
        os.posix_fadvise(f.fileno(), 0, 0, os.POSIX_FADV_DONTNEED)
resident = []
for i in range(0, len(files), 2048):
    rows = subprocess.check_output(["fincore", "-bno", "RES", *files[i:i+2048]])
    resident.extend(map(int, rows.split()))
print("COLD files", len(files), "resident bytes", sum(resident))
assert len(resident) == len(files) and not any(resident)
PY
}
case "$stage" in
    prepare)
        run prepare "$main"
        sha256sum store.sqlite > master.sha256
        cat master.sha256
        cold native
        run native "$main"
        exit 0 ;;
    noise) arms=(main main) ;;
    pair1|pair3) arms=(main pr) ;;
    pair2) arms=(pr main) ;;
    *) exit 2 ;;
esac
sha256sum -c master.sha256
mkdir "$stage"
i=0
for arm in "${arms[@]}"; do
    echo "ARM $arm"
    i=$((i+1))
    dir="$stage/$i"
    mkdir "$dir"
    cp --reflink=never store.sqlite "$dir/"
    (cd "$dir"; cold store.sqlite; run "$arm" "${!arm}")
done

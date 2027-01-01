#!/usr/bin/env bash
set -euo pipefail
d="$CARGO_TARGET_DIR/release"
src="$1"
out="$2"
first_rlib() {
  local pat="$1"
  local f
  for f in "$d"/deps/$pat; do
    if [[ -f "$f" ]]; then
      echo "$f"
      return 0
    fi
  done
  echo "missing rlib matching $pat in $d/deps" >&2
  exit 1
}
rustc --edition=2021 -O -L "dependency=$d/deps" \
  --extern "postgres=$(first_rlib 'libpostgres-*.rlib')" \
  --extern "libc=$(first_rlib 'liblibc-*.rlib')" \
  --extern "layerfs_content=$d/liblayerfs_content.rlib" \
  --extern "layerfs_vfs=$d/liblayerfs_vfs.rlib" \
  --extern "layerfs_history=$d/liblayerfs_history.rlib" \
  --extern "layerfs_storage=$d/liblayerfs_storage.rlib" \
  --extern "layerfs_overlay=$d/liblayerfs_overlay.rlib" \
  --extern "layerfs_persistence=$d/liblayerfs_persistence.rlib" \
  --extern "layerfs_telemetry=$d/liblayerfs_telemetry.rlib" \
  --extern "layerfs_project=$d/liblayerfs_project.rlib" \
  --extern "layerfs_store_service=$d/liblayerfs_store_service.rlib" \
  -o "$out" "$src"

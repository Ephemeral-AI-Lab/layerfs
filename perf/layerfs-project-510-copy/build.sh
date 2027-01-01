#!/usr/bin/env bash
# In a dedicated Linux LayerFS build Sandbox. One private target per revision.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
: "${CARGO_TARGET_DIR:?use a private build target}"
out=$CARGO_TARGET_DIR
rev=${1:?pass the 14-character source ID}
case "$rev" in
  32ccb90bb8e6f0|32dca580ab56cf|32c0d2e0c96cc2|32c2d3ba1507d1) ;;
  *) exit 2 ;;
esac
cd "/layerfs/workspaces/rev-$rev"
export CARGO_TARGET_DIR="$out/trace-$rev" CARGO_PROFILE_RELEASE_DEBUG=line-tables-only
cargo build --release --locked --offline --features layerfs-cli/tls --bin layerfs -j 16
cp "$CARGO_TARGET_DIR/release/layerfs" "$out/copy-$rev"
if [[ $rev == 32ccb90bb8e6f0 || $rev == 32dca580ab56cf ]]; then
    dep="$CARGO_TARGET_DIR/release/deps"
    link=(rustc --edition=2021 -C opt-level=3 -C debuginfo=line-tables-only -L "dependency=$dep")
    "${link[@]}" --extern layerfs_machine="$(echo "$dep"/liblayerfs_machine-*.rlib)" \
        --extern layerfs_protocol="$(echo "$dep"/liblayerfs_protocol-*.rlib)" \
        -o "$out/guest-$rev" - < "$here/guest.rs"
    flags=()
    if [[ $rev == 32ccb90bb8e6f0 ]]; then flags=(--cfg before); fi
    "${link[@]}" --extern layerfs_store="$(echo "$dep"/liblayerfs_store-*.rlib)" \
        -o "$out/step-$rev" "${flags[@]}" - < "$here/step.rs"
fi

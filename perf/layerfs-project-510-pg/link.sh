set -eu
d="$CARGO_TARGET_DIR/release"
rustc --edition=2021 -O -L "dependency=$d/deps" \
  --extern "postgres=$(ls "$d"/deps/libpostgres-*.rlib | head -1)" \
  --extern "libc=$(ls "$d"/deps/liblibc-*.rlib | head -1)" \
  --extern "layerfs_history=$d/liblayerfs_history.rlib" \
  --extern "layerfs_storage=$d/liblayerfs_storage.rlib" \
  --extern "layerfs_persistence=$d/liblayerfs_persistence.rlib" \
  -o "$d/$1" "$2"

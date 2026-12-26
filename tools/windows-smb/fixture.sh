#!/bin/bash
# Each invocation uses a fresh home. Keep the test Branch as the record.
set -euo pipefail
umask 077
bindir=${4:-"$HOME/layerfs/target/debug"}
[[ $bindir = /* && -x $bindir/layerfs ]] || { echo "Missing LayerFS CLI in $bindir" >&2; exit 1; }
export PATH="$bindir:$PATH" LAYERFS_CALLER=windows_smb_probe
action=$1
name=$2
[[ $name =~ ^lfs-smb-[a-f0-9]{16}$ && $(id -u) != 0 ]]
lab="$HOME/$name"
export LAYERFS_ROOT="$lab/home"
mountpoint="$lab/volume/work"
here=$(dirname "$(realpath "$0")")
case "$action" in
    init)
        mkdir "$lab"
        mkdir "$LAYERFS_ROOT" "$lab/seed" "$lab/volume" "$mountpoint" "$lab/volume/control"
        printf base > "$lab/seed/seed.txt"
        layerfs --version --json
        layerfs store create local --machine linux-host
        layerfs project init local/fixture "$lab/seed"
        layerfs branch fork local/fixture work main
        echo "Fixture $lab"
        ;;
    mount)
        layerfs workspace mount local/fixture work --host --name probe --path "$mountpoint"
        ;;
    serve)
        mountpoint -q "$mountpoint"
        exec docker run --network none --hostname lfsprobe --add-host lfsprobe:127.0.0.1 --pull never --rm -i --name "$name" \
            --mount "type=bind,source=$lab/volume,target=/vol" \
            --mount "type=bind,source=$here,target=/probe,readonly" \
            "$3" timeout 92s bash /probe/serve.sh "$(id -u)" "$(id -g)"
        ;;
    check)
        test ! -e "$mountpoint/seed.txt"
        test "$(cat "$mountpoint/kept.txt")" = base
        test "$(stat -c %h "$mountpoint/kept.txt")" = 1
        test "$mountpoint/Workspace.cpp" -ef "$mountpoint/src/Workspace.cpp"
        for fn in "$lab/volume/control" "$mountpoint"; do
            stat -c '%n inode=%i links=%h mode=%a' "$fn/original.txt" "$fn/alias.txt"
            test "$fn/original.txt" -ef "$fn/alias.txt"
            test "$(stat -c %h "$fn/alias.txt")" = 2
            test "$(cat "$fn/original.txt")" = linked
            test "$fn/locked.txt" -ef "$fn/second.txt"
            stat -c '%n permissions=%a' "$fn/locked.txt" "$fn/second.txt"
            test ! -w "$fn/second.txt"
        done
        ;;
    verify) layerfs store verify local ;;
    commit) layerfs workspace commit host:probe -m 'SMB native hard links' ;;
    unmount) layerfs workspace unmount host:probe ;;
    discard) layerfs workspace unmount host:probe --discard ;;
    *) exit 2 ;;
esac

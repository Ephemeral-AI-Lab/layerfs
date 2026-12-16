# Native macOS benchmark runner

Thin wrapper over [Ephemeral-AI-Lab/layerfs-benchmark](https://github.com/Ephemeral-AI-Lab/layerfs-benchmark) (pinned at `adfa4f4`) for running LayerFS 2.0 benchmarks natively on `macos-host` (`APFSX` or `NFSv3`).

## Quick start

```bash
# 1. Build release binaries
cargo build --release --locked -p layerfs-cli -p layerfs-daemon

# 2. Run the 9-suite author comparison set (auto-selects APFSX on macOS 27+ with DI2, else NFSv3)
python3 tools/bench/macos/run.py --profile author

# 3. Copy the generated fixed-template summary into the PR comment
cat ~/.cache/layerfs-mac-bench/PR-COMMENT.md
```

## Profiles and options

- `--profile smoke`: runs `fs-workspace-one-shot/tiny-files-read` (`T1 1k` only) to verify environment capture, route detection, and report formatting.
- `--profile author` (default): runs `fs-workspace-one-shot` (5 suites) + `fs-store-calls` (4 suites), matching the 9 SQLite suites published on `main`.
- `--profile full`: runs all 5 batches / 21 suites (`--prepare-bench-data` fetches `click` and installs `s1/node_modules` for `fs-storage`; `fs-basic` requires `fio`, `mdtest`, `mpirun`, and `smallfile` + `PyYAML`).
- `--route auto|apfs|nfs`: defaults to `auto`; `nfs` forces `LAYERFS_MACOS_ROUTE=nfs`; `apfs` pins `LAYERFS_MACOS_ROUTE=apfs`.
- `env.py` probes `hw.model`, chip, cores, RAM, `sw_vers` product/build version, `layerfs machine doctor macos-host --detail --json` (`machine.macos_route`), and a live scratch mount's `mount` filesystem type (`apfs` vs `nfs`).

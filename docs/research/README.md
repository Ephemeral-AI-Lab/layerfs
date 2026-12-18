# LayerFS research documents

> **Status:** Research and history; informative and not a released product
> contract.

Released behavior is under [`../versioned/`](../versioned/). The former
roadmap is [archived](../README.md#removed-roadmap-and-raw-evidence). Everything
here is supporting context.

## Collections

- [FUSE Exec redesign specification (#49)](https://github.com/Ephemeral-AI-Lab/layerfs/blob/792715f00a2dbfcf0cb8435ae84862cce972dc90/docs/roadmap/0.1/0.1.3/fuse-exec-rewrite-spec.md)
- [FUSE Exec redesign requirements checklist](https://github.com/Ephemeral-AI-Lab/layerfs/blob/792715f00a2dbfcf0cb8435ae84862cce972dc90/docs/roadmap/0.1/0.1.3/fuse-exec-redesign-requirements.md)

- [AgentFS adjacent-product study](https://github.com/Ephemeral-AI-Lab/layerfs/blob/313b6ee4d570772375bcff05727fd0e277f8c039/docs/research/agent-fs/README.md)
- [AI-native filesystem vision](https://github.com/Ephemeral-AI-Lab/layerfs/blob/313b6ee4d570772375bcff05727fd0e277f8c039/docs/research/vision/README.md)
- [Historical V2 replacement work](https://github.com/Ephemeral-AI-Lab/layerfs/blob/313b6ee4d570772375bcff05727fd0e277f8c039/docs/research/history/v2-replacement/README.md)
- [Historical V3 engineering work](https://github.com/Ephemeral-AI-Lab/layerfs/blob/313b6ee4d570772375bcff05727fd0e277f8c039/docs/research/history/v3/README.md)
- [Agent guide history](history/agents-guides/README.md): status text moved out of the agent guides (2026-11-16)

- [LayerFS vs Btrfs on 157 snapshots](layerfs-vs-btrfs-157/REPORT.md): why Btrfs used more space in the 1.0.0 dsh-dedup comparison
- [A real workload profile for the PostgreSQL Store](store-workload-profile/README.md): the lab Stores per Commit, per plane and over time, read against the concurrency model (2026-12-18)

The AgentFS study, the vision paper, the V2 and V3 history, the extent
normalization analysis and the 0.1.6 sandbox snapshot review were removed
from the tree on 2026-12-12; they stay readable at commit
[`313b6ee4d5`](https://github.com/Ephemeral-AI-Lab/layerfs/tree/313b6ee4d570772375bcff05727fd0e277f8c039/docs/research).
None of this defines the current product or roadmap.

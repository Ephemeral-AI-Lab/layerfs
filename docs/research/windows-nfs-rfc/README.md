# Windows NFSv3 Branch export RFC

> **Status:** Proposal package for review; no target release selected. Not a released product contract.

This RFC asks whether LayerFS should take forward a **native, read-only
loopback export of one stored Branch** for Windows Explorer. An internal
feasibility exercise read a real SQLite-backed Branch through a wire client;
the built-in Windows client mounted it from a normal user session. Those
are separate observations, not a general Windows support claim. The current
WSL2, macOS NFS and Sandbox paths stay unchanged.

Read these in order:

1. [RFC: scope, design, risks and decisions](RFC.md) — what maintainers are
   asked to approve and which current contracts stay in force.
2. [Reusing the macOS NFS server](reuse.md) — where the existing server
   ends and Windows discovery, mounting and Store admission begin.
3. [Experiment observations](evidence.md) — what was seen, why early runs
   failed and what remains unverified.
4. [Acceptance plan](validation.md) — the evidence and repeatable tests a
   public candidate would need before being offered to users.

This package is documentation only. Review does not require any separate
checkout or unpublished material. The proposal cites public specifications,
vendor documentation and LayerFS documentation available in this tree.

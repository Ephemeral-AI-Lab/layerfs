# Tricky: one-shot or long-lived Workspace

> **Status:** Current general guide.

## When

Every step needs a decision: mount for one command and unmount at once, or
keep the Workspace mounted while the task runs.

## The choice

| Situation | Workspace | Why |
| --- | --- | --- |
| a command, a check, a format, a quick test | **one-shot**: mount, exec, then commit or discard, unmount (0.15–0.25 s; #887, 2026-12-02) | nothing to keep; no overlay left on disk |
| a build iterated before its result is worth committing | **long-lived for the task**, committed once at the end | per-call commits would record every intermediate build |
| repeated builds on a host mount | long-lived for the task | a cold mount's first build is slower than a warm one |
| dev servers, watchers, browser tests, a daemon under test | long-lived while they run | they outlive one command |
| keeping it warm for the next task | **never**: commit, unmount, mount next time | the overlay stays at its peak size, and the mount does not follow its Branch |

## One-shot

```text
layerfs workspace mount <project> <task> --sandbox <box> --name <agent>-once
layerfs workspace exec <box>:<agent>-once '<command>' --stream
layerfs workspace unmount <box>:<agent>-once --discard
```

`--discard` drops what the command made: a check's output, a test cache.
When a later step starts from it (a formatter's edits, generated code the
task keeps), run `workspace commit <box>:<agent>-once -m '<what it made>'`
before a plain `unmount` instead.

## Long-lived

```text
layerfs workspace mount <project> <task> --sandbox <box> --name <build>-src
layerfs workspace exec <box>:<build>-src '<build>' --stream
# ... edit, run again, inspect ...
layerfs workspace commit <box>:<build>-src -m '<the build worth keeping>'
layerfs workspace unmount <box>:<build>-src
```

Name it after the build it serves (`<build>-src`; its output mount
`<build>-target` when the output has a project of its own), not after the
task or the session: a Workspace mounted again under the same name in the
same Sandbox lands on the same path, so the build's fingerprints stay valid
across tasks.

## Check

- After `unmount`, `sandbox get <box> --with stats` no longer lists that
  Workspace, and its overlay is gone.
- `workspace status` before unmount shows only what you meant to discard.
- The next task's build reuses the committed output without a full rebuild.

## Pitfalls

- **A long-lived mount does not see its Branch change.** A `file` write or
  another agent's Commit arrives only at its next `workspace commit`.
- **Its overlay holds disk until unmount**, even after a commit.
- **A mount path follows the Workspace's name.** Never write it into a
  config, a compiler flag or a script; read it from the `workspace mount`
  answer, and keep the name fixed so the path stays put.
- **Don't keep a mount between tasks to stay warm.** Commit first; the next
  mount starts warm from the Branch.

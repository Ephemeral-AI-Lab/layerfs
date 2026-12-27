# Rust, two Stores, one script

**Question:** how should several agents on several machines share a Rust build, with the best balance of speed and storage?

**Decision (2026-12-25):** one saved build of `main` that every task mounts and discards; `incremental/` on the Sandbox's own disk;
a task builds only the test programs it runs, and lints the whole workspace; one builder builds, saves and tests `main` whenever it moved; no fixed
cadence. Replaces the once-a-day rule of
[Build Save reuse](build-save-reuse.md). Applied in the [Rust example](../examples/rust-layerfs.md).

**Environment:** three Linux machines, 30 CPUs and 226 GiB each, one PostgreSQL Store on the local network, LayerFS 6369697c (release
build). The machines were shared, so times vary with load; one run each unless said.

## Where `incremental/` and the build live

LayerFS source, seconds, three machines. Each cell: no change / a low crate, first build / the same, second build / the top crate.

| Arm | Machine 1 | Machine 2 | Machine 3 |
| --- | --- | --- | --- |
| all on the mount | 5.4 / 183 / 73 / 10 | 5.7 / 238 / 100 / 11 | 5.4 / 194 / 83 / 12 |
| **`incremental/` on the Sandbox's disk** | 4.8 / 211 / 50 / 8 | 5.3 / 266 / 83 / 8 | 5.6 / 328 / 159 / 19 (load 70) |
| `incremental/` saved in the Store | 6.7 / 145 / 74 / 10 | 5.9 / 139 / 77 / 10 | 4.8 / 171 / 77 / 11 |

Saving `incremental/` makes a task's first low-level build faster but more than doubled what a refresh stores (759 MB against 292 MB).
On the Sandbox's disk, later builds were faster on two of the three machines.

## A new task, cold and warm

| Project | Cold | Warm | Saved build |
| --- | --- | --- | --- |
| ripgrep | 13 s | 1 s | 0.25 GB |
| fd | 58 s | 1 s | 0.46 GB |
| axum | 80 s | 8 s | 2.1 GB |
| LayerFS | 308 s | 7 s | 5.8 GB, 2.1 GB stored |

## A new task's edit, then build

One machine, up to 30 jobs, one run each. "Cold" is a fresh Sandbox that keeps everything on its own disk, package download included.
"First" is the task's first build after an edit, "next" the build after a second edit of the same file.

| Edit in | Crates rebuilt | Warm: first / next | Cold: first / next |
| --- | --- | --- | --- |
| ripgrep, top crate | 1 | 6 / 3 s | not measured |
| ripgrep, low crate | 7 | 9 / 5 s | 15 / 2 s |
| fd | 1 | 6 / 2 s | 62 / 1 s |
| axum, top crate | 12 | 32 / 9 s | not measured |
| axum, low crate | 59 | 39 / 10 s | 82 / 7 s |
| LayerFS, top crate (`layerfs-cli`) | 1 | 24 / 9 s | not measured |
| LayerFS, middle (`layerfs-workspace`) | 4 | 50 / 37 s | not measured |
| LayerFS, low crate (`layerfs-content`) | 20 | 170 / 51 s | 202 / 25 s |

- The first build after an edit is slower than the next: `incremental/` starts empty in each task.
- Later builds are slower on the mount than on the Sandbox's own disk. For the low LayerFS crate the warm start is 32 s ahead after one build
  and level after two or three; a task that builds there more often finishes sooner cold, but keeps a whole target on its machine's disk.
- `round --check` after such edits: axum 19-22 s, LayerFS 9 / 15 / 63 s (top, middle, low).

## Why a repeat build is slower on the mount

The low LayerFS crate, second build, one Sandbox, 30 jobs. Processor time is the same in every row (450-475 s): the extra time is waiting.

| Kept off the mount | Seconds | Requests to the mount |
| --- | --- | --- |
| nothing | 51, 51 | 890,000 |
| object files only | 48, 49 | not counted |
| object files, and the libraries each program links | 40, 39 | 157,000 |
| those, and the finished programs | 30, 31 | 109,000 |
| everything (the target on the Sandbox's own disk) | 28, 33 | - |

- Every request to a mounted folder takes the one lock of its Workspace. The two threads that serve the mount each waited for it 53% of the
  time, against each other and the thread that frees replaced files: together about one processor's work, for 30 compilers.
- The rebuild links 272 programs and writes a whole new one each time: about 5 GB in all, replacing as much.
- Traced later: 116,800 of 118,600 READs are for those new programs (the linker reads a page before it patches it), 87 for libraries. The
  208,000 GETATTRs come from the kernel's rules for a writeback mount and cannot be switched off by LayerFS. Work that changes files
  takes 47 % of the FUSE threads' processor time, opens, reads and lookups 13 %.
- Two fixes in LayerFS were tried inside its rules (no new thread or lock, no format change): larger WRITEs and reuse of deleted rows made
  this rebuild about 5 % faster (11 pairs); cheaper repeated reads made no difference that could be shown.
- Object files are copied to the mount because `incremental/` is on another disk and cannot be hard-linked. This costs only about 3 s.
- The rows come from a compiler wrapper made for this test. It is not part of `rust_build.py`.

## What keeping it current costs (LayerFS)

| Change on `main` | Build and lint | Save | Stored |
| --- | --- | --- | --- |
| small | 20–26 s | 1–2 s | 5–7 MB |
| two merges reaching low crates | 220 s | 54 s | 284 MB |
| a large merge | 131 s | 53 s | about 385 MB |
| 18 real merges, each saved | - | 4-180 s | 270 MB each on average, up to 660 MB |

A build saved by `done` costs only the Save (3–79 s), since the task had built it already.

## Eighteen real merges, replayed twice

LayerFS's own 18 merges of one night (5e282a3e6 to c66844f45), one to two scripted agents on each of three machines. Every agent makes one
mistake, repairs it, edits again, tests, merges `main`, publishes. Both replays ended with exactly the source of the real `main`.

| | Every agent builds everything | Agents build only the tests they need; one builder saves `main` |
| --- | --- | --- |
| Time an agent waits per change (17 changes) | 554 s | 214 s |
| First build after an edit / next | 182 / 46 s | 48 / 9 s |
| Lint and build before publishing, repeats included | 222 s | 110 s |
| Publishes refused because `main` had moved | 13 | 18 (each repeat costs about 35 s, not 94) |
| Saved builds | 18 | 9 |
| Growth of the build Store (2.2 GB at first) | 4.8 GB | 3.3 GB |
| Mean load of the machines | 24 | 21 |

The builder used 808 s to build and lint and 793 s to save. The same change on one machine, both ways, two runs each: a low crate 450 against
105 s, a middle one 266 against 97 s. `cargo test --workspace --test <name>` reuses the saved build: no crate is compiled a second time; [why not
`-p`](#does-a-narrowed-build-reuse-the-saved-one). The second column became the script's `test` and `keep`.

Neither replay ran the whole test suite on `main`; it takes about 16 minutes.

In the script itself, on LayerFS (2026-12-25): a builder's round took 66-248 s and 12-94 s to save; its full test run 281 programs in 16 minutes,
twice, with 246 and 244 failures (kernel mounts, databases), none of them called new and one that passed alone recognised as such. (That
version left out six programs whose feature is on by default; the script now runs all 287.) The extra
build after the lint, which keeps a save warm when a procedural macro changed, took 4 s. A second agent, new to the pages, set axum up from nothing
and published six changes: setup 132 s with a crate mirror, first test after an edit 27-35 s, next 7-15 s, lint 9-38 s.

A second fault was found while this went into the script: build and lint share procedural macros, and each remembered only its own sources. A macro
changed, built and changed back left the lint judging against the changed one.

The first version of the builder was wrong: `main` moved between its build and its lint, and the saved build claimed changes it had never
compiled. One run now works on one fixed Commit.

## Does a narrowed build reuse the saved one?

LayerFS after the 18 merges, in a new task with nothing edited, one command after the other, 2026-12-25:

| Command (`cargo test --locked ... --no-run`) | Crates compiled | Test programs | Target |
| --- | --- | --- | --- |
| `--workspace --tests` | 0 | 287 | 5,842 MB |
| `--workspace --test <name>`, one of the content, cli and vfs crates each | 0 | 1 | 5,842 MB |
| `--workspace --test commit --test custody` | 0 | 2 | 5,842 MB |
| `--workspace --lib` | 0 | 23 | 5,842 MB |
| `-p layerfs-content --test merge_walk_side`, in another task | 3 | 1 | 5,871 MB |
| `-p layerfs-cli --test command_line`, after it | 29 (70 s) | 1 | 6,181 MB |

On 2026-12-13 the second kind of command had compiled 127 crates ([Rust build shape](rust-build-shape.md)), with an older LayerFS and its build
settings of that time. The reason was not looked for. The script prints the number of crates each step compiled, so a return would show.

## Jobs and linker (LayerFS, a low crate: first / second build)

| Linker | 15 jobs | 30 jobs |
| --- | --- | --- |
| GNU ld | 223 / 56 s | 172 / 51 s |
| rust-lld | 211 / 63 s | 150 / 63 s |

No clear gain from `rust-lld`, one run each: the default linker stays.

## Is a warm build ever stale?

A random test ([`tools/rust_build/fuzz.py`](https://github.com/Ephemeral-AI-Lab/layerfs/blob/main/tools/rust_build/fuzz.py)) edits, reverts, breaks, merges, publishes and restarts tasks, runs documentation tests and other commands between them, then compares the
program's output with its source.
Scripts weakened on purpose (no time rule; only the last source compared; a narrowed build counted as a full one) were caught, and so
was the rule used until 2026-12-25, which compared with every source since the last full build: stale in 4 of 6 runs. The final script
passed 12 runs of 7 minutes, more than 900 steps, on three machines, and the exact tests beside it (`keep.py`, `faults.py`,
`shared_macro.py`).

The speeds on this page were measured with that earlier rule. With the final script a LayerFS task compiled nothing before its first edit
(lint 7 s, build 5 s) and one crate after an edit in the lowest one (19-22 s for one test program, 66 s for the lint).

## Lessons

- `branch publish` gives a file with unchanged bytes its old time back. A build published to `main` therefore looks partly stale:
  each saved build stays on its own Branch and `main` holds a pointer.
- Comparing with the source of the last full build is not enough, nor with every source tried since: a target also holds what that build
  does not compile, such as a library only the documentation tests use, or a crate built with features that were on for a while. The
  random test found the first only when it ran documentation tests. Each file now has the time its content last changed.
- `workspace exec` answers the last 1 MiB of an output. Whatever a script must read whole, it writes to a file and reads in pieces.
- A first version of the random test could not fail. Check that a test catches a broken script before trusting it.

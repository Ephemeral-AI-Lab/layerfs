# Perf scenarios

Seven common kinds of `{perf}` change. Find yours, copy its diagram, and put
your own numbers in. Every number here is an example.

| What is slow or heavy | Scenario | Main count | Often [pays with](trade-offs.md) |
| --- | --- | --- | --- |
| reading or listing through a mount | [1. Fewer kernel requests](#1-fewer-kernel-requests) | kernel requests by type | a little RAM |
| a remote PostgreSQL Store | [2. Fewer round trips](#2-fewer-round-trips) | round trips | RAM for the buffer |
| changing or saving files | [3. Cheaper writes and saves](#3-cheaper-writes-and-saves) | SQLite statements and commits | RAM for the group |
| a command such as a search | [4. A call without a mount](#4-a-call-without-a-mount) | checks, from the code | RAM for the lookup |
| memory | [5. Less memory](#5-less-memory) | peak and idle MB | speed and CPU |
| the size of the Store | [6. Less disk](#6-less-disk) | KB for each save | CPU, slower reads |
| four Workspaces at once | [7. Several Workspaces at once](#7-several-workspaces-at-once) | time waited | RAM times Workspaces |

- **One diagram is the default.** When a change fits two scenarios, draw
  both, and mark the one that holds the main goal.
- **Keep the same boxes before and after.** Leave out a box that plays no
  part, such as the kernel in scenario 3.
- **The numbers are measured:** they match the
  [counts](mini-bench.md#counts) in `result.json`, or a count from the code.
- Every scenario still brings the full results table: a gain in one number
  can cost another.

## 1. Fewer kernel requests

**Use it when** reading or listing through a mount is slow, even with a local
Store.

```text
Reading 1,000 small files through a mount, first time

BEFORE
 +---------+  3,000   +---------+  4,000   +---------+    10    +---------+
 | program | -------> | kernel  | -------> | daemon  | =======> | Store   |
 +---------+  calls   +---------+ requests +---------+  trips   +---------+
                           |
            +-----------------------------+
            | lookup, open, read, release |
            | for each file               |
            +-----------------------------+

AFTER
 +---------+  3,000   +---------+  2,000   +---------+    10    +---------+
 | program | -------> | kernel  | -------> | daemon* | =======> | Store   |
 +---------+  calls   +---------+ requests +---------+  trips   +---------+
                           |
                +--------------------+
                | lookup, read       |
                | - open   - release |
                +--------------------+

* changed   + new   - removed       ---> same machine   ===> network or disk
```

| | Before | After |
| --- | ---: | ---: |
| Requests for each file | 4 | 2 |
| Time | O(F) | O(F), half the work |
| Memory | O(1) | O(1) |

F = files.

- **Show:** requests by type, and the first and the second read apart.
- **Watch out:** the kernel remembers what it read. A warm run hides the gain, or invents one.

## 2. Fewer round trips

**Use it when** it is fast on this machine and slow with a remote PostgreSQL
Store.

```text
Reading 1,000 small files from a PostgreSQL Store 10 ms away

BEFORE
 +---------+  3,000   +---------+  4,000   +---------+  1,000   +---------+
 | program | -------> | kernel  | -------> | daemon  | =======> | Store   |
 +---------+  calls   +---------+ requests +---------+  trips   +---------+
                                                |
                                 +-----------------------------+
                                 | asks for one file at a time |
                                 +-----------------------------+

AFTER
 +---------+  3,000   +---------+  4,000   +---------+    10    +---------+
 | program | -------> | kernel  | -------> | daemon* | =======> | Store   |
 +---------+  calls   +---------+ requests +---------+  trips   +---------+
                                                |
                                +-------------------------------+
                                | + asks for the next 100 files |
                                |   together, 8 MB at most      |
                                +-------------------------------+

* changed   + new   - removed       ---> same machine   ===> network or disk
```

| | Before | After |
| --- | ---: | ---: |
| Round trips | 1,000 | 10 |
| Time | O(F) trips | O(F / 100) trips |
| Memory | one file | 8 MB at most |

F = files.

- **Show:** round trips and KB returned, with a 10 ms delay. Add an [order](diagrams.md#order-and-waiting) diagram.
- **Watch out:** data asked for early and never used. The opposite case reads one file only.

## 3. Cheaper writes and saves

**Use it when** changing many files, or saving them, is slow.

```text
Changing 1,000 small files, then saving

BEFORE
 +---------+  1,000   +---------+  28,000  +---------+    40    +---------+
 | program | -------> | daemon  | =======> | overlay | =======> | Store   |
 +---------+  writes  +---------+statements+---------+statements+---------+
                                                |
                                 +-----------------------------+
                                 | 28 statements and 3 commits |
                                 | for each file               |
                                 +-----------------------------+

AFTER
 +---------+  1,000   +---------+  8,000   +---------+    40    +---------+
 | program | -------> | daemon* | =======> | overlay | =======> | Store   |
 +---------+  writes  +---------+statements+---------+statements+---------+
                                                |
                                +------------------------------+
                                | 8 statements for each file,  |
                                | 1 commit for up to 100 files |
                                +------------------------------+

* changed   + new   - removed       ---> same machine   ===> network or disk
```

| | Before | After |
| --- | ---: | ---: |
| Statements for each file | 28 | 8 |
| Commits | 3,000 | 10 |
| Time | O(F) | O(F), less for each file |

F = files. The overlay is the SQLite file that holds a mount's unsaved changes.

- **Show:** statements and commits in the overlay and in the Store, disk added, and one pair of a 1 GB run.
- **Watch out:** a group must have a limit, and a stop halfway must not lose what was already saved.

## 4. A call without a mount

**Use it when** a command such as a search is slow, with no mount involved.

```text
Searching 1,000 files with 200 hidden folders, no mount

BEFORE
 +---------+    1     +---------+    2     +---------+
 | command | -------> | search  | =======> | Store   |
 +---------+   call   +---------+ queries  +---------+
                           |
           +-------------------------------+
           | compares each file with every |
           | hidden folder: 200,000 checks |
           +-------------------------------+

AFTER
 +---------+    1     +---------+    2     +---------+
 | command | -------> | search* | =======> | Store   |
 +---------+   call   +---------+ queries  +---------+
                           |
          +---------------------------------+
          | looks up only the folders above |
          | each file: 3,000 checks         |
          +---------------------------------+

* changed   + new   - removed       ---> same machine   ===> network or disk
```

| | Before | After |
| --- | ---: | ---: |
| Checks | 200,000 | 3,000 |
| Time | O(F × H) | O(F × D) |
| Memory | O(H) | O(H) |

F = files, H = hidden folders, D = folders above a file.

- **Show:** time and CPU at two sizes, and a count of the work from the code, since these calls log none.
- **Watch out:** the opposite case is no hidden folders at all: it must not get slower.

## 5. Less memory

**Use it when** memory is high at its peak, or stays high when nothing runs.

```text
Saving one 900 MB file

BEFORE   the daemon holds the whole file
         file [##############################] ---> daemon ---> Store
         held |##############################|  900 MB, grows with the file

AFTER    * the daemon holds one part at a time
         file [###][   ][   ][   ][   ][   ]   ---> daemon* --> Store
         held |#|                                 8 MB, fixed limit
```

| | Before | After |
| --- | ---: | ---: |
| Peak memory | O(S) | O(1), 8 MB |
| With 4 Workspaces | 3,600 MB | 32 MB |
| Time | O(S) | O(S) |

S = file size.

- **Show:** peak and idle memory, with 1 and with 4 Workspaces.
- **Watch out:** time and CPU often rise a little. Idle memory may not rise at all.

## 6. Less disk

**Use it when** the Store grows much faster than the data that changed.

```text
Saving 100 times, one new file each, in a folder of 10,000 names

BEFORE   save 1    [p1][p2][p3] ... [p100]     400 KB
         save 2    [p1][p2][p3] ... [p100]     400 KB   every page again
         100 saves                              40 MB

AFTER    save 1    [p1][p2][p3] ... [p100]     400 KB
         save 2         [p2*]                    4 KB   only the changed page
         100 saves                             0.8 MB
```

| | Before | After |
| --- | ---: | ---: |
| Disk for each save | O(N) | O(1), one page |
| After 100 saves | 40 MB | 0.8 MB |
| Time to read | O(1) | O(1) |

N = names in the folder.

- **Show:** the Store's size after one save and after 100, against the size of what changed.
- **Watch out:** a change to a stored format waits for the owner's yes, and older Stores must still open.

## 7. Several Workspaces at once

**Use it when** one Workspace is fast, and four together are slow.

```text
Four Workspaces save at the same time     p = prepare, 80 ms   S = publish, 20 ms

BEFORE   preparing happens inside the turn
         W1  [pppp S]
         W2          [pppp S]
         W3                  [pppp S]
         W4                          [pppp S]
        time 0       100     200     300     400 ms

AFTER    * only publishing takes the turn
         W1  [pppp][S]
         W2  [pppp]   [S]
         W3  [pppp]      [S]
         W4  [pppp]         [S]
        time 0     80          160 ms
```

| | Before | After |
| --- | ---: | ---: |
| The last one is done after | 400 ms | 160 ms |
| Time in the turn | O(W × (p + S)) | O(W × S) |
| CPU | the same | the same |

W = Workspaces, p = prepare, S = publish.

- **Show:** each Workspace's own time with 1 and with 4, and CPU for all of them together.
- **Watch out:** a new thread, lock or order of turns waits for the owner's yes. One Workspace alone must not get slower.

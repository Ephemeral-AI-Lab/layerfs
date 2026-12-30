# Merge

> **Status:** Current architecture guide for LayerFS 2.0.0; maintained with the source.

Merging two lines of history into one tree, within [Compare and merge](README.md).

| | |
| --- | --- |
| Source | [`merge/`](../../../../core/crates/layerfs-content/src/merge) |

## Merge decisions

`merge_roots` merges `ours` and `theirs` against their common `base`
([`roots.rs`](../../../../core/crates/layerfs-content/src/merge/roots.rs)). Trivial cases return at once:

| Roots | Result |
| --- | --- |
| `ours == base` or `ours == theirs` | `theirs`, nothing built |
| `theirs == base` | `ours`, nothing built |
| ours and theirs in different inode scopes | `InvalidRecord("merge scope")` |

Otherwise the merge works **by serial** ([`walk.rs`](../../../../core/crates/layerfs-content/src/merge/serial/walk.rs)): it
walks only the `from` side's changes from the base (`inode_changes(base,
from)`) and reads each changed serial's value on the `into` side.
`MergeInput::decide_from` picks `from`; the other side is `into`, the tree
the result is built on.

**Which side is walked.** The work follows `from`'s changes, so the merge
should walk the side that changed less. `WalkSide::Smaller` chooses it
before the walk: a probe (`LeafProbe` in
[`pages.rs`](../../../../core/crates/layerfs-content/src/compare/pages.rs))
compares each side's inode table with the base's, reading branch pages only,
and counts the leaf pages they do not share. The two probes take turns of
256 steps; the first to end is the smaller side, and a tie goes to ours.
`MergeOutcome::walked` names the side walked. A bounded merge (the lane)
cannot ask for `Smaller`: `InvalidRecord`.

The result does not depend on the side walked, but for root ids and serial
numbers (owner, 2026-12-17): tree pages follow the update path, and fresh
serials follow the walk. Three rules keep the rest equal:

| Rule | What it fixes |
| --- | --- |
| Naming | A decision is named on ours' tree where ours holds the serial, else on theirs'. Paths, `.lww` matches and conflicts are the same either way. The lane names on the side it walks (theirs): its ours is a Workspace's tree, which recorded bindings do not name. |
| Metadata | Two metadata forms of one value merge in ours/theirs order, not `from`/`into` order. |
| Order | Conflicts at one path are sorted by kind with the metadata conflicts (`mode`, then `attribute`) last, then hunks: today's order, the content decision then the metadata merge. |

Some cases only a walk of ours decides as today. A walk of theirs (outside
the lane) stops at the first one and the merge walks ours instead. The
decision there and every name after it write nothing; files both sides
changed that were decided before it may already be in the Save, as the same
content-addressed objects the walk of ours writes again:

| Trigger | Where |
| --- | --- |
| One side deleted a serial the other changed | `decide_change` |
| Theirs bound a base serial that ours deleted, or moved a folder | `added` in [`names.rs`](../../../../core/crates/layerfs-content/src/merge/serial/names.rs) |
| A name both sides rebound binds a folder on any side, or its decision writes a file | `collide` |

The walk of ours keeps its records under its own kinds (offset by `1 << 8`).
The stopped walk's records stay in the caller's scope until it is released,
and its work (`decided`, `work`, `naming`) counts in the outcome. The worst
case is the probe, theirs' deciding pass up to the trigger, and today's walk
of ours.

```text
 inode_changes(base, from), 256 serials per window
        |
        v  per window: read into(s) for every s in one demand, then
        |  prelocate the listing roots the window's changed directories
        |  read (base and from where they differ, and into): <= 768 ids,
        |  one demand, so each directory's reads send no locate (#355)
        v  for serial s:  b = base(s), f = from(s), i = into(s)
   i == f ------------------------------> nothing to do
   f is a directory --------------------> merge its names (name points)
   f, i both present, i != b -----------> decide(b, f, i) at s's path
   i == b (only from changed) ----------> take f
   b, f present, i absent --------------> defer (into deleted it)
   b, i present, f absent, i != b ------> defer (from deleted it)
```

When both sides changed one entry, `Decider::decide` picks the result. An
entry is its kind plus, for a file or symlink, its content; two directories
are the same entry and their children decide
([`entries.rs`](../../../../core/crates/layerfs-content/src/merge/decide/entries.rs)). Rules apply in this order:

| # | Case (b = base, o = ours, t = theirs) | Result | Conflict |
| --- | --- | --- | --- |
| 1 | `o` same as `t`, or `o` same as `b` | theirs | — |
| 2 | `t` same as `b` | ours (or absent) | — |
| 3 | a `/.lww` rule matches the path | side with newer mtime, ours on a tie | — (`LwwDecision`) |
| 4 | `o`, `t` regular files; base, ours, theirs all text within the merge's bounds | `merge3` text | `content` (base present) or `add/add` (no base) when a hunk remains |
| 5 | `o`, `t` regular files; the first of base, ours, theirs that is not text within the bounds | ours | `binary` (not UTF-8, a NUL byte, or a base that is not a regular file) or `too_large` (past the bounds) |
| 6 | one side a non-directory, the other absent | the kept side, with deletion markers if text | `modify/delete` (ours kept) or `delete/modify` |
| 7 | anything else (kinds disagree) | ours if present, else theirs | `type` |

The entries at one name can be different files, when a side moved one there.
Whether a side changed the name, or its mode, is told by its own entry; what the
other side changed in that same file, at another name, is taken along. When that
change gives the file the bytes the base has at the name, `b` is left out: the
two are decided as files both sides put there, an `add/add` conflict unless they
are the same.

"Same" for regular files means the same bytes (`same_content`), not the same
root. In a bounded merge (the publication lane) bytes are compared only up
to `MAXIMUM_TEXT_BYTES`; larger files compare by root, so the lane's hold
does not grow with file size.

The merge's bounds (#1265): before the lane a side may hold
`MAXIMUM_MERGE_TEXT_BYTES` (8 MiB), and a side past 1 MiB at most
`MAXIMUM_MERGE_TEXT_LINES` (2^18 + 1 lines); in the lane,
`MAXIMUM_TEXT_BYTES` (1 MiB). A side the lane
cannot merge but the merge before it could is not a conflict: the Commit is
refused `LaneText`, nothing is published, and the next Commit decides it
before the lane: it merges the file, or reports its conflict (`binary`,
`too_large`). A table of more than 4,096 cells compares lines by number,
one hash of each line, so its time grows with its cells, not with how long
the lines are; a smaller table compares lines directly, and its other
side's lines at most 64 times each. A side too large to read whole is
judged text by its first 8,000 bytes, as git does: a large binary stays
`binary`. `merge3` indexes the lines of each side at their byte offsets, 4
bytes a line, matches the base to each side into a table of 4 bytes a base
line without holding the operations, and sizes the merged text before it
writes it, so its memory is the three inputs, the merged text, the lines a
conflict copies into its hunk, 4 bytes a line of each side and 4 more a
base line for each of its two matches. While it matches a side past one
table it also holds, and frees before the next side, a map with one entry
per distinct line, a few dozen bytes each: the largest part per line.
With both bounds no merge holds more
than the costliest one before #1265: `merge_text_cost` measures every shape
at both bounds and holds them to the 180 MiB that 1 MiB of empty lines took
then.

## Last writer wins

`/.lww` holds gitignore-style patterns ([`lww.rs`](../../../../core/crates/layerfs-content/src/merge/rule/lww.rs)). The rules
come from the visible destination before any unit is reverted for
`branch.merge` (`RulesFrom::Ours`), and from the Branch head
(`RulesFrom::Theirs`) for merge-on-commit. The same tree supplies every
`%include`, even when the other side wins the unit containing that file.

| Syntax | Meaning |
| --- | --- |
| `#` at the start of a line | comment. As in gitignore, a `#` later in a line is part of the pattern, so `*.json # note` matches nothing; a `branch.merge` Conflict names such rules in its message and as `lwwComments` (#1149) |
| `!pattern` | negates: clears an earlier match |
| trailing `/` | ignored |
| pattern containing `/` | anchored at the root |
| `*`, `?` | within one name |
| `**` | spans names; `**/` at a name boundary is zero or more directories |
| `%include <file>` | applies another file of the same tree in place at each occurrence. The path is read from the root with empty and `.` names dropped, so `./.gitignore`, `/.gitignore` and `.gitignore` are one file and `dir/` reads `/dir` (a directory contributes no rules). A path with no name left, or with a name no tree can hold (`..`, `\`, over 255 bytes), leaves the line an ordinary rule rather than fail the merge; as a lookup does, the check is per name, with no limit on the whole path or on its number of names. An include back to an active file is skipped. The loader admits at most 16 distinct paths in forward order, including `/.lww` and any absent or non-text paths it reads. |

The last matching rule decides. A path both sides changed that a rule matches
takes the side whose entry has the newer modification time, ours on a tie: the
entry's own, also where that side holds it at another path. A deleted path takes
the time of its nearest surviving parent directory.

The loader reads each admitted path once. It visits those files in reverse
include order to keep the last occurrence of each source rule, so nested
repeats avoid expanding the full rule list. Matching starts with the highest
priority rule and stops at the first match, including a negation.
[`Rules::load` and `matching`](../../../../core/crates/layerfs-content/src/merge/rule/lww.rs)

`MergeOutcome::rules` carries the loaded rules with every path the load
resolved and the entry's kind and content root (`None` when the merge loaded
none: an equal-roots shortcut, or a verified reuse — the caller still holds
what it passed). A caller that merges again against a head that may share
the same rule files passes them as `MergeInput::reuse_rules`: the merge
re-resolves those paths (at most 16) on its own rules side and borrows the
parsed rules when each path still has the same kind and content root; a
changed, added or removed rule file loads again. The identity fixes the
bytes, so reuse reads exactly what a load would.

An unanchored pattern confined to one component checks the basename for a
whole-path glob, or checks components in order for an inherited rule. The
general matcher seeds the eligible starts together and advances two state
rows once per token. A single `*` propagates state forward only within a
component, while `**` can cross a separator.

## Places and names

A move follows its serial: an edit inside a directory one side moved lands
at the new path. The names of each listing are decided one by one; then each
directory one side moved, deleted or made again gets one place in the result,
one where a side holds it.

```text
  directory d (serial 12) changed on from
    base listing   from listing   into listing
    a -> 20        a -> 20        a -> 20
    b -> 21        (gone)         b -> 21      into kept b: take from
    c -> 22        c -> 30        c -> 31      both rebound c: decide
                   n -> 40        n -> 41      both added n: decide
                                               (two new dirs: absorb)
```

| Part | Rule | Source |
| --- | --- | --- |
| Name points | At each name `from`'s listing changed: `into` already binds what `from` binds, nothing; `into` binds what the base bound, take `from`'s binding; both rebound, decide by the entries. Two new directories at one name merge by name into `into`'s. A name that depends on where a directory ends is decided with the places. | [`names.rs`](../../../../core/crates/layerfs-content/src/merge/serial/names.rs) |
| Moved directory | It is where the side that moved it holds it. Both moved it, to two places: `into`'s, and a `type` conflict. One path in two directories is one place when the two are merged by name, or when one side alone moved the directory it is in. One that would end inside itself goes back to its other place, a `type` conflict. A directory both sides hold but an older base does not: the side that holds it where the base had another one, now gone, did not move it. | [`settle.rs`](../../../../core/crates/layerfs-content/src/merge/serial/settle.rs) |
| Deleted directory | The other side moved it: kept whole at the new place. Else it stays with only what the other side added or changed in it, and so does each directory above it that was deleted too. A file changed or replaced in it that a `/.lww` rule gives to the deletion goes, and is reported as decided, also when the directory, or one made again in its place, leaves the result with it. | [`keep.rs`](../../../../core/crates/layerfs-content/src/merge/serial/keep.rs) |
| Directory made again | An entry a side took out of a directory, and put back into the one it made again there, was moved: it outlives its deletion by the other side, but gives way where that side moved it elsewhere. A file put back at its own name is no new one there: it gives way to the one the other side put at that name. A directory kept whole that meets the one the other side made again in its place is merged with it, and keeps only what was added or changed in it. | [`names.rs`](../../../../core/crates/layerfs-content/src/merge/serial/names.rs) |
| Two directories at one name | Each held by one side alone: merged by name into `into`'s, their modes and attributes as those of one directory. One that both sides hold merges with no other. An empty one gives way; else it goes back to its other place and the name is a `type` conflict. | [`rivals.rs`](../../../../core/crates/layerfs-content/src/merge/serial/rivals.rs) |
| A directory and a file or symlink at one name | Decided as two entries. A directory that keeps nothing but what its side added to it, made again or not, gives way without a conflict; with an edit or a moved entry in it, the name is a `type` conflict. No `/.lww` rule takes a directory that holds an entry of both sides, whichever side's it is, nor the last place of one that both sides hold: against a file, the name is a `type` conflict. A file that lost the place theirs moved it to stays where ours holds it, and keeps each other name either side gave it; an empty directory there gives way to it when it is the base's at that name, or that one made again. | [`rivals.rs`](../../../../core/crates/layerfs-content/src/merge/serial/rivals.rs) |
| Order | A name is settled again when an entry moves onto it or away from it. A conflict is decided at once. What leaves the result without one leaves last, theirs' before ours', when nothing can move into it any more. The contents of what one side deleted and the other changed are decided after the places. | [`settle.rs`](../../../../core/crates/layerfs-content/src/merge/serial/settle.rs) |
| Brought back | The subtree of a directory kept whole for `from`, as `from` holds it, and the directories only the places changed. | [`places.rs`](../../../../core/crates/layerfs-content/src/merge/serial/places.rs) |

A file with several names is decided at one of them. Where each side removed or
replaced another of its names, the file goes, with an edit one side made in it.
Where the name it is decided at binds another file, and it stays at another
name, it has its own side's value there.
Where one side moved the directory that holds a file, and the other took the
file out of it or put it back into one it made again, the file has both names.

Paths are named only where a rule needs one, from `BindingHints` when given,
else by breadth-first `locate` ([Compare and merge](README.md#naming-changed-inodes)).
A directory a side holds where the base does is named as the base names it,
without asking for its bindings, and so is a file whose bindings do not name
it: a Workspace's own tree has none recorded.
A file both sides changed is not named when at most one of them changed its
content root and its metadata, inline on every side, has no mode changed two
ways: neither a `/.lww` rule nor a conflict can apply. That is most files
two Workspaces of one Branch edit, since each merge gives the other's files a
new time (#1409). The side with the new root is then the decided entry, its
time included, even when that root holds the base's bytes in another form.

Every look-up of a name or a serial descends from its tree's root, so one
merge keeps the tree pages it decoded, at most `MERGE_PAGE_BYTES` (1 MiB),
until it ends.

## Metadata

A serial both sides changed, and a file or symlink one side replaced by
another inode at a name the merge decides (a program that saves a file by
renaming a new one over it), merges its metadata key by key
([`metadata.rs`](../../../../core/crates/layerfs-content/src/merge/decide/metadata.rs),
[`attribute/merge.rs`](../../../../core/crates/layerfs-content/src/filesystem/tree/attribute/merge.rs)):

| Key changed by | Result |
| --- | --- |
| neither / only `into` | `into`'s value |
| only `from` | `from`'s value |
| both, the same way | that value |
| both, two ways | the decided entry's value |

Metadata is compared as the whole attribute set (`same_inode`), so root and
inline forms of equal metadata are no change and an opaque attribute change
is a change. Mode and mtime are compared decoded; every other key by its
value root, which is canonical, and a removed key is a change like any
other (#1395). On a non-directory, modes changed two ways are a `mode`
conflict, and any other key changed two ways is one `attribute` conflict at
the path; an mtime changed two ways is no conflict.

When every side's metadata is an inline row, only mode and mtime merge,
with no read. When any side keeps a tree, the distinct root pages of base,
ours, theirs and the decided entry are read in one batch, and one walk of
the trees in key order, one leaf of each at a time, finds each tree's mode
and mtime and merges every other key; equal trees and each distinct mode or
mtime value are read once, and no root page is read twice. A stored form
that already holds the merged fields and keys is kept (the decided
entry's, then ours, then theirs); otherwise an inline row when the decided
entry's form is inline and no other key is kept; otherwise one canonical
tree is built, from the kept keys the walk held (up to 64), or by walking
the trees again for more. Value roots of other keys move by identity and
are never read.

## Branch merge timestamps

When an explicit Branch merge writes a merge Commit, it compares the
destination's visible tree with the clean result after conflict and LWW decisions. It stamps new inodes and
changed contents, including a file that replaces different contents at an
existing name. A retained inode with identical bytes keeps its destination
mtime, and its resolved mode and other attributes carry through. Hard links
share one timestamp. A folder follows the same rule: a retained folder
whose listing is unchanged (its content root equal to the destination's,
so the same names bind the same inode serials) keeps its destination
mtime, with its mode carried through, whatever time the source gave it.
A folder whose listing changed keeps the merged result's time, the one
[Metadata](#metadata) decided: it is not stamped with the merge clock,
which is for file contents. So a Branch whose only changes are `touch`ed
files and folders, times a Commit saves (layerfs-project#387), publishes as
no change, and a divergent merge of it changes nothing in the destination.
An advance that brings no file contents still fast-forwards to the incoming
node, its times included ([`branch.merge`](../../api/sdk/branch.md#branchmerge)).
The timestamp pass skips equal inode and directory pages,
keeps its work in bounded merge records, and rewrites metadata with the
existing inode formats. With `/.lww` rules, the restamp of files ours
changed reads the base→ours, ours→result and base→theirs inode differences
in one serial order and looks no serial up. [Timestamp construction](../../../../core/crates/layerfs-content/src/merge/branch_time.rs)

What the pass asks the Store for follows windows, not single files and
folders:

- **Changed files**, 256 at a time. Two whole-file objects differ exactly
  when their roots do, so one demand for the recorded lengths decides them
  and their contents are not read; the small states of chunked files are read
  in one more. Two chunked files of the same length still read their extents
  one file at a time.
- **Changed folders**, up to 128 at a time: their old and new listings, then
  what the names bound to other inodes hold, 256 names at a time. A file that
  replaces another at a name does not show in the inode of either, so these
  names are compared too. A folder of more than one page is read alone.
  At most 1,024 folders and 4,096 names, plus one round, are kept read ahead;
  at that limit a round reads only folders needed before all that is kept, and
  gives up as much of what is needed last. Folders with the same two listings
  are read together.
- **Not together:** metadata in a tree of its own, as extended attributes need,
  is read file by file where a time is taken or set.

Only the reads are ahead: the folders are decided one by one, the last
deferred first, because an inode met under two folders keeps the later
decision. [Replaced names](../../../../core/crates/layerfs-content/src/merge/replaced.rs)

The stamp is the caller's wall clock, advanced past any later time a
changed file already holds, never a time derived from the sides: output
built after both heads were saved (a target kept in another Branch or
outside LayerFS) must still look older than a source the merge changed.
The merge result is therefore deterministic in its files, not in its root:
two merges of the same sides give the same bindings, bytes and modes, and
differ only in the times of the inodes this pass stamped. `commit.diff`
lists a path whose only difference is its time as `mtime` with
`content: false` ([Commit diff](../../api/sdk/commit.md#commitdiff)).

`branch.publish` runs the same pass against `main`'s head with the
publication clock (`stamp_publication`). It also keeps `main`'s time where
a byte-identical file with one link, or a folder with the same listing,
replaced the inode at a path. `verify_publication_times`, the Store audit's
check of a published root against its source Commit, accepts exactly
these differences: the same inodes, each differing at most in its mtime,
folders included.

When the result is the incoming root, every file retained from the
destination already has the incoming bytes. The second pass cannot add
a source. With `/.lww` rules the stamp then names only the files marked
in the first pass, 256 at a time. As for a Workspace Commit, recorded
names are checked in batches against the result, up to the root. Every
live name must match for a hard link to be derived. Missing or incomplete
bindings require a walk of the result, retaining matches and exclusions
only for the marked files.

For other results, even an unchanged derived file can require restamping
a retained source. Walk base against the result until the first proven
output. A hard link qualifies when the count of its matching names reaches
its link count. These counters use the merge's bounded scratch records.
With recorded bindings, stop there. One nonmatching result name already
proves a stamp candidate is a source, including a hard link. Only the
remaining candidates need name checks. The Store supplies just the newest
bounded part of the name history.
Without hints, finish the same walk and retain only stamp candidates. A
tree with no matching output may require visiting every name. On PostgreSQL each
window of a listing (64 names) first locates its folders' listings, both
sides, in one demand (`ChangeWalk::prelocating`, the `prelocate` port as
in the merge walk, #355), so the walk sends a locate per window, not per
folder.

## Workspace Commit merge times

A Workspace is built in while other Workspaces commit, so a merge that a
Commit makes with a moved head must not bring in a source older than the
build output already there (#1409). After `merge_roots`, before the lane and
again for what an in-lane step merges, `stamp_workspace_merge` compares the
merged root with the one the Workspace showed and gives the merge clock to
each file whose content differs, whichever side its bytes came from, a file
with conflict markers included. The times are part of the merged root, so
the live view and the Commit hold the same ones.
[Workspace times](../../../../core/crates/layerfs-content/src/merge/workspace_time.rs)

| File | Time |
| --- | --- |
| Content new to the Workspace, or at a name that held other content | the merge clock; one second past its own time when that is later |
| Same bytes as shown: untouched, `touch`ed, `chmod`ed, or saved over by an editor | as merged ([Metadata](#metadata)), but never earlier than a time this Workspace gave the file since its base |
| Changed by this Workspace alone | as merged: its own edit's time |
| Matched by a `/.lww` rule at every name (derived output) | as merged; one second before the clock when it is not older than the clock |
| Merged by a `file` call: content the head already holds | the head's time, so a later `--unchanged-since` does not see it as changed |
| Folders | as merged |

Contents and replaced names are read together as for a
[Branch merge](#branch-merge-timestamps), the changed files 512 at a time.
In the lane no payload is read: a file is taken as changed when its root is. Only with `/.lww` rules are the
changed files named: from recorded bindings, one catalogue lookup per 512 files
and one per folder level not named before, each name then checked in its
folder's listing. A file whose names are not all recorded, such as one
below a folder this Workspace just renamed, is found by listing the tree, at
most once per merge and outside the lane; in the lane that file, and no
other, is taken as a source.

The lane holds up other Commits, so a step there that brings in more than
`LANE_MERGE_PATHS` inodes of new content, or compares more than eight times
as many files and replaced names, is refused `LaneMerge`; nothing is changed,
and the next Commit merges them before the lane. The times another
Workspace's merge committed for one large change bring in no content, so the
merge itself holds them to the larger number too. What the head deleted, and
names only one side of a folder binds, are walked but not counted.

A Workspace with no edit of its own that takes in changed content therefore
commits the new times. Each Workspace that still shows the old content does
so once, since it may have built that content after the last one did; one
that already shows the new content takes the newer time as it is and
answers `UpToDate`. So one change makes at most one Commit of times per
Workspace behind, and then no time moves. A Workspace that has built the new
content can see its time move that often, and builds it again. A head that
changed no content is taken without a Commit.

A time the Workspace gave can be the clock of its own last merge: one that a
conflict kept from being committed, or the step before the lane. Nothing may
have been built of that content yet, so an earlier time another Commit holds
for the same bytes, by a `touch`, an editor's save or a rename, does not
replace it. The base side's inodes, read only for files whose time went back,
tell such a time from one the Workspace merely showed, which is taken as it
is.

Five limits. The clock is read when the merge is made, before the Save, so a
build that runs during the Commit can still read the old source and leave
output newer than the new one: do not commit a Workspace that is building.
When the Commit is published but its reply or its install fails, the next
Commit installs that merge with the clock it had: rebuild what was built in
between. A changed time is a change to `--unchanged-since`: after such a
Commit it refuses a Commit from before it for those files, and the caller
reads them again. A time the Workspace has committed belongs to the base: a
later Commit that gives the same bytes an earlier one (`commit --force` from
an older head, `touch -d`, `cp -p`) is taken as it is, so build after the
Commit that brought the content in. And the merge clock takes the place of
the time the content was written, which is what a merge unit (`branch merge
--units`) compares: a Workspace that commits only to take in the head makes
that content the later write, and it can win a unit over a change made before
that Commit.

The Commit counts its logical size and records its directory bindings on the
merged root from before the pass (`MergeReport::untimed`): times change
neither. The rewritten inode pages are read back from the finished Save when
it lists what the merge changed.

Unlike `branch merge`, the pass does not restamp the sources this Workspace
itself changed when derived output comes in from the head.

## Conflict markers

`merge3` is a three-way line merge ([`text.rs`](../../../../core/crates/layerfs-content/src/merge/decide/text.rs)). Base lines
matched on both sides, by the mapping `match_lines` gives at 4 bytes an
entry, split the texts into chunks.
Marker labels are copied verbatim. Each LF in either label counts toward
the opening line of every subsequent hunk.

```text
 chunk changed on one side      -> that side's lines
 chunk changed the same on both -> those lines
 chunk changed differently      -> marker block, reported as a Hunk:

   line N   <<<<<<< ours-label        Hunk.line = N (1-based)
            ...our lines...           Hunk.ours
            =======
            ...their lines...         Hunk.theirs
            >>>>>>> theirs-label

 deletion (ours kept)           deletion (theirs kept)
   <<<<<<< ours-label             <<<<<<< ours-label (deleted)
   ...text...                     =======
   =======                        ...text...
   >>>>>>> theirs-label (deleted) >>>>>>> theirs-label
```

| Item | Value | Source |
| --- | --- | --- |
| Labels | `branch.merge`: `<left>@<commit>` and `<right>@<commit>`; merge-on-commit: `workspace` and `<branch>@<head>` | [`history/branch.rs`](../../../../engine/crates/layerfs-store-service/src/history/branch.rs), [`commit/merge.rs`](../../../../engine/crates/layerfs-store-service/src/workspace/commit/merge.rs) |
| `has_markers` | true when a text holds an opening line, a later `=======` line and a later closing line. One trailing `\r` on a line is ignored, so a block re-saved with CRLF or mixed line endings is still a block (#276); a separator line with a second `\r` or other text after `=======` is not one | [`text.rs`](../../../../core/crates/layerfs-content/src/merge/decide/text.rs) |
| `paths_with_markers`, `text_has_markers` | Returns each named regular file with its content root and whether it holds a complete block in valid UTF-8 text without NUL bytes (`text_has_markers`, the one predicate). A root in the given verdicts (sorted by root) is decided by its verdict after the path lookup alone, with no payload read (#272): a root's bytes never change. The merge records the verdict of each conflicted file it writes (`MergeOutcome::verdicts`) from the bytes it wrote. Merge-on-commit checks the pending conflict paths and the files its merge marked (next row), and refuses a Commit while one still has a block. | [`markers.rs`](../../../../core/crates/layerfs-content/src/merge/decide/markers.rs) |
| `MarkedFiles` | The files a conflicted merge wrote blocks into, by inode serial and by path and folder serial (#1584). `find` takes them from the merged root: a changed inode whose content root has a marked verdict. `check` looks at the conflict paths, the names, the inodes and the names in their folders, so a rename on either side or another hard link does not hide a block. It returns where it found each, for the next check. A file at no known path is named by listing up to 4,096 folders; one not found there is left out of the list, or the conflict paths stand for it when no other file is listed. With no refused Commit in between, it does not follow a file that the Workspace gives another name or folder and then replaces by a new inode; it does when only a folder above it was renamed. Past the paths the comparison lists, the same goes for a file the other side renamed. A hard link the comparison did not list is not followed once a new file replaced it | [`marked.rs`](../../../../core/crates/layerfs-content/src/merge/decide/marked.rs) |

The 1 MiB input limit applies to the three-way text merge. Its output can
exceed that limit. A later Commit checks an oversized pending conflict in
ascending 1 MiB read windows with a bounded mapping page cache (each
window's payload in calls cut by exact canonical lengths, #272), keeping
only the marker state, a line prefix and any incomplete UTF-8 character
between reads. The prefix is long enough to tell `=======\r` from a longer
line, and a line's `\r` and `\n` may fall in different windows, so the
windowed check and `has_markers` agree on CRLF lines. The check validates
the whole file and propagates read failures even after it finds a complete
block. It stops after the window holding the first NUL or invalid UTF-8
byte, because such a file is not text and cannot hold a block. The path
lookups of one check share their tree pages through one `compare::Memo`;
file payload is read past it.

A merged or marker file takes the kind and metadata of the side it came
from (`like`) and is constructed with `construct_bytes` into the merge's
consumer.

## Building the result

```text
 merge.decide  pass 1: decide each changed serial, record decisions
      |
 merge.places  moved directories, deferred serials, survivors
      |
 merge.plan    pass 2: write directory rows and values from records
      |
 merge.update  update_filesystem_streamed_backed(into, plan rows)
      v
   MergeOutcome { root, conflicts, lww, rules, verdicts, decided, work, hinted, naming, walked }
```

| Part | Rule | Source |
| --- | --- | --- |
| Plan | Values, fresh serials and changed names as point records keyed by serial and name. Header, value and fresh serial passes use independent key windows. The writer takes each chunk’s first name from its encoded bytes when writing the index. | [`build.rs`](../../../../core/crates/layerfs-content/src/merge/plan/build.rs), [`rows.rs`](../../../../core/crates/layerfs-content/src/merge/plan/rows.rs) |
| Fresh serials | From the caller's `fresh` callback; a file value keeps its source serial only when that cannot give one serial two values. A mounted Workspace that installs the result may still have the old serial held by its kernel (a cwd, an open descriptor): each request that names it answers ESTALE and the mount keeps serving ([kernel routes](../../engine/kernel-routes/fuse.md#requests-and-replies-request-attributesrs)). | [`build.rs`](../../../../core/crates/layerfs-content/src/merge/plan/build.rs), [`eval.rs`](../../../../engine/crates/layerfs-vfs/src/job/eval.rs) |
| Assignment | A source serial starts with packed carrier and inode pairs. Held points can grow in place. On the first backed overflow (pair 810), the plan indexes each distinct value once and replaces the source point with a flag recording whether the source itself was used. Each later lookup reads the flag and at most one 81-byte pair. The key excludes the derived link count, and a hit must match the full logical value. A failed write abandons this attempt’s scratch. | [`assignment.rs`](../../../../core/crates/layerfs-content/src/merge/plan/assignment.rs) |
| Spill | Runs use chunks of at most 60 KiB. Decoders borrow held bytes and inline ranks, and take ownership of backing reads. New records fit within an 8 MiB charge or go to the caller's `IndexedEditBacking` records. An existing held assignment can grow past the charge when a hard link receives another distinct value. Without records a `Resident` store is used. Fresh ranks fit inside the existing held entry, so ranking adds no held charge. Spilled ranks retain their eight-byte big-endian encoding. Both in-memory maps read the same ordered 64-key windows. Only a nonempty window from backing records needs combining with held keys. A second walk (a rerun) adds `1 << 8` to each kind. | [`spill.rs`](../../../../core/crates/layerfs-content/src/merge/plan/spill.rs) |
| Result | One backed update of `into`, the same canonical producer and route as a Workspace Commit. No plan rows: `into`'s root unchanged. | [`build.rs`](../../../../core/crates/layerfs-content/src/merge/plan/build.rs) |
| Outcome | Conflicts sorted by path, then kind (`mode`, then `attribute`, last), then hunks; `.lww` decisions by path, then rule. `clean()` is true when there are no conflicts. | [`roots.rs`](../../../../core/crates/layerfs-content/src/merge/roots.rs), [`outcome.rs`](../../../../core/crates/layerfs-content/src/merge/outcome.rs) |

Callers in the engine:

| Caller | `decide_from` | `rules_from` | `bound` | records |
| --- | --- | --- | --- | --- |
| `branch.merge` | `Smaller` | `Ours` | none | merge records |
| Commit merge before the lane (`merge_candidate`) | `Smaller` | `Theirs` | none | merge records |
| Commit merge in the publication lane (`merge_in_lane`) | `Theirs` | `Theirs` | `LANE_MERGE_PATHS` (1,024) | none |

Merge records are one operation's working state, kept by the process doing
the work and never sent to the Store (`Store::merge_records`,
[`merge_records.rs`](../../../../engine/crates/layerfs-persistence/src/storage/spill/merge_records.rs)):
in memory up to `RESIDENT_BYTES` (8 MiB), then in a private, nameless SQLite
file of that one operation in the folder of the process's overlay template,
which goes with the operation; a merge costs the Store no transaction on
either engine. The operations that use them:

| Call | Records for |
| --- | --- |
| `branch.merge` | the merge of the roots, then the time stamps of the merged root (`branch.merge.time`) |
| `branch.merge` with merge units | reverting each unit to the side it takes (`merge_units`, `units.revert`) |
| Commit merge before the lane (`merge_candidate`) | the merge of the roots, then the time stamps of the merged root (`merge.time`) |
| `branch.publish` | the time stamps of the published root (`branch.publish.time`) |
| any of these, a Commit, and its merge in the lane, over a tree from before a `project.hide_path` | taking the hidden paths out of that tree (`whiteout.rs` `derived`), one set of records per tree: a hidden folder releases everything below it. Under the lane too: the records open nothing of the Store, but the lane is then held for a time that grows with the hidden folder, not bounded by `LANE_MERGE_PATHS`. That needs a Commit whose head before the lane predates the hide and another Commit landing before its lane |

## Revert

Merge units let `branch.merge` take a group of paths whole from one side
([`units.rs`](../../../../core/crates/layerfs-content/src/merge/rule/units.rs), [`revert.rs`](../../../../core/crates/layerfs-content/src/merge/rule/revert.rs)).

```text
 Units::new(patterns)        reject empty names, duplicates, comments,
        |                    "//", control characters, all-negated units
 unit_changes(base, ours)    per unit: changed paths, latest mtime
 unit_changes(base, theirs)
        |
 decide_units                unit both sides changed: later side wins,
        |                    ours on a tie
 revert_units(loser)         loser's paths in the unit bound as in base
        |
 merge_roots_with_destination(base, ours', theirs', ours)
                             merge the reverted trees with rules from ours
        |
 stamp_branch_merge          use the same rules to identify derived output
```

| Rule | Source |
| --- | --- |
| A unit covers every path one of its patterns matches and everything below; the first listed unit wins; the root is in none. | [`units.rs`](../../../../core/crates/layerfs-content/src/merge/rule/units.rs) `unit_of` |
| A path is changed when added, deleted, or its kind, bytes or metadata differ; a new serial with the same kind, bytes and metadata is not a change. | [`units.rs`](../../../../core/crates/layerfs-content/src/merge/rule/units.rs) `changed` |
| The revert binds, at every path of a lost unit, what the base binds there. A base directory the side moved elsewhere is rebuilt under a fresh serial; a restored file the side also binds elsewhere keeps one serial and counts as a cross link. | [`revert.rs`](../../../../core/crates/layerfs-content/src/merge/rule/revert.rs) |
| State per unit and side is a count and a time, never a path list. | [`units.rs`](../../../../core/crates/layerfs-content/src/merge/rule/units.rs) |

When reverting a unit changes our tree, the merge loads the rules from
the original visible destination before checking for equal roots. Even
when it can take a tree whole, the timestamp pass needs those rules.

The engine wires units in [`history/merge_units.rs`](../../../../engine/crates/layerfs-store-service/src/history/merge_units.rs).

## Related

- [Compare and merge](README.md): the comparisons a merge is built on.
- [Filesystem trees: Updates](../filesystem-trees/updates.md): the backed
  update that builds the merged root.
- [Files](../files/README.md#construction): `construct_bytes` for merged and
  marker files.
- [Engine: Commit](../../engine/commit/README.md) and
  [Engine: Store calls](../../engine/store-calls/README.md): the callers.
- [Fork and merge](../../flows/merge.md): the flow across layers.

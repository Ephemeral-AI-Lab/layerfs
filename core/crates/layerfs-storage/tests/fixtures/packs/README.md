# Packs written by real LayerFS builds

Each file holds what one build stored for the same few Saves. The tests in
[`pack/stored_packs.rs`](../../pack/stored_packs.rs) read every object back
with today's reader, so a pack version cannot stop being readable unnoticed.

Two versions already had: the whole files in versions 11 and 14 are refused
by their version number. A group of them is one bare record, and since version
17 the reader expects framed records. Only Stores of SQLite schema 9
(2026-09-21) held such packs, and those are refused at open. The test records
the refusal.

**These files are frozen.** A Store may hold such packs, so a failing read is a
fault in the code. When a build starts to write another version, add a file
for it and keep the others.

| File | Commit | Date | Written then |
| --- | --- | --- | --- |
| `v9-v10-v11-v13.txt` | `a5c54df16` | 2026-09-21 | ordinary 9, chunk 10, whole-file 11, singleton 13 |
| `v9-v14-v15-v16.txt` | `4d8e6e2ab` | 2026-09-21 | whole-file 14, chunk 15, singleton 16 (payloads stored as they are) |
| `v9-v15-v16-v17.txt` | `a1faf957e` | 2026-09-21 | whole-file 17 (several records in a group) |
| `v16-v18-v19-v20.txt` | `a82dcddc1` | 2026-10-18 | whole-file 18, ordinary 19, chunk 20 (16 directory slots); the last commit before version 24 |
| `v16-v23-v24-v25.txt` | `8b701f42f` | 2026-11-06 | whole-file 23, ordinary 24, chunk 25 (directory of the pack's own groups); a commit from before version 26 merged |
| `v16-v23-v25-v26.txt` | `c2f93cf9c` | 2026-12-26 | ordinary 26 (directory and extent pages as programs); what is written today |

## The Saves

- Store `small`: three whole files, an edit of one of them against it, a
  chunked file with a run that does not compress, and an edit of that file. So
  the chunk and whole-file packs hold whole records and records against a base,
  and from version 14 on also payloads stored as they are.
- Store `wide` (1 MiB cutoff): whole files too large for a normal pack, one of
  them saved against a small file. The last two files hold that one
  against its base.
- Store `inodes` (from version 19 on): 1,000 inodes, then one changed, which
  gives inode pages whole and against a base, and the branch above them (from
  version 24 on also against a base).

## Not held

- Inode pages in version 9, and in version 19 before 2026-10-13. Their values
  were in pooled value packs (versions 12, 21 and 22), which today's reader
  refuses.
- A file too large for a normal pack, stored against a base, in version 13 or
  in version 16 before 2026-10-28 (`3b10fef9c`). The limit on a chain's bytes
  left room for one only on a base of less than about 1 KB.
- Directory, attribute and symlink pages, filesystem roots and extent branches.
  They are stored as the extent and inode pages here are: whole, or as a program
  for a directory page or an extent branch since version 26.

## The lines

| Line | Meaning |
| --- | --- |
| `store <name> <cutoff>` | the lines below belong to this Store |
| `value <ordinal> <hex>` | one stored inode value |
| `pack <id> <sha256>` | the pack's bytes follow; the hash is of all of them |
| `hex <bytes>`, `zero <count>`, `noise <offset> <count>` | the bytes: as they are, zeros, or a part of `noise(600_000)` in `stored_packs.rs` |
| `object <id> <role> <canonical length> <group> <record>` | an object in the pack above |

The packs were dumped by a test program added to each commit's
`layerfs-storage`, with no change to its source. The Saves of today's file are
in `written_now` in `stored_packs.rs`; the dump program and the scripts around
it are kept on the LayerFS Branch `shared/layerfs core-format-tests-checks`,
under `/checks/core-format-tests/`.

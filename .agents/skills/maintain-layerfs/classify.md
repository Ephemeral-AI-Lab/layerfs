# Classify

Two things get a class: the change, before you test it, and every finding,
before you report it.

**Contents:** [The change](#the-change) · [A finding](#a-finding) · [How bad](#how-bad) · [Who causes it](#who-causes-it) · [How sure](#how-sure) · [What happens to it](#what-happens-to-it) · [Also holds the change](#also-holds-the-change) · [Write it down](#write-it-down)

## The change

1. **Check the type.** The diff decides, not the title:

   | The author says | but the diff | so it is |
   | --- | --- | --- |
   | `refactor` or `perf` | changes a result, a refusal or a message | also `fix`, `feat` or `change`: split it. If it cannot be split, it has the type that comes first in the [list](../contribute-to-layerfs/SKILL.md#pick-the-type), and brings what both ask |
   | `fix` | adds an option, a call or a new behaviour | `feat`: it needs approval first |
   | `fix` | gives the same results, only faster or with less memory | `perf`: it needs a script and a gain. Memory that grew without a limit stays `fix` |
   | any other type | makes something work differently that worked as the docs say, and nothing was wrong | `change`: it needs the owner's approval first |
   | `docs` or `setting` | changes shipped code | the type of that code |

2. **Check for a public change,** at any type. Compare the
   [command table](tests.md#by-what-the-change-touches) before and after, and
   give each difference its
   [class](../contribute-to-layerfs/guides/public-changes.md#the-class):
   breaks, adds or differs. Breaks and adds need the owner's approval on the
   issue.
3. **List what it touches,** with the rows of
   [tests you must run](tests.md#by-what-the-change-touches). Look at what
   the changed functions reach, not only at the changed files. Unsure
   whether it touches a row? Then it does.

## A finding

```text
 How bad is it?        S1  S2  S3  S4       the worst case that can happen
      |
      v
 Who causes it?        this change          it does it, or claims to fix it
      |                already on main      shown by running it there
      v
 How sure are you?     seen                 a test or a call shows it
      |                read                 you can name the lines and the order
      |                suspected            it might, and you cannot yet say how
      v
 S1, S2 or S3, by this change ----> holds the change
 S1 or S2, only suspected ---------> holds it until someone has tried it
 S1, S2 or S3, already on main ----> does not hold it: open its own issue
                                    and go on
a security finding ----------------> never in public: see below
 S4 -------------------------------> the author decides
```

**Between two classes, take the worse one.** Only a reviewer makes a class
milder, with the reason in the report. The author can bring proof, not a
verdict.

## How bad

The review policy's
[severities](https://github.com/Ephemeral-AI-Lab/layerfs/blob/main/docs/policy/code-review.md#issue-priority),
for a finding too:

| | What happens | Examples from real LayerFS bugs |
| --- | --- | --- |
| **S1** | data or history is lost, changed or unreadable; an answer says something was done and it was not; a secret or a scope is open | a merge drops a file and reports no conflict; a restore of an older backup replaces a newer Store and reports success |
| **S2** | a crash, a hang, a mount or Store that stays broken; growth without a limit; a broken rule of the owner; a slowdown over the limit on a hot path | Commits wait for each other for good; after one full disk, every later Commit is refused |
| **S3** | a wrong or incomplete answer, or a wrong refusal, that has a way around it; a message with wrong advice | a write is refused `Busy` though nobody else writes; a status lists no changes while a Commit holds them |
| **S4** | wording, names, format, a smaller improvement | a misspelled help line |

- **Judge the worst case, not the likely one.** "Only under load" or "only
  when two do it at once" does not make it milder: agents do that all day.
- **Follow a wrong answer to its end.** An incomplete list is S3. If something
  deletes, closes or overwrites because of it, it is S1.
- **Silent is worse than loud.** Lost work with a refusal is S2 or S3; lost
  work with a success is S1.

## Who causes it

- **This change:** it does it, it makes it easier to hit, or it leaves it in
  the very thing it claims to fix.
- **Already on `main`:** you ran the same case on `main` and saw it there.
  Without that run, it counts as this change's, whatever the author says.

## How sure

- **"Found by reading, not tried" is not an end.** Try it, or show the line
  that makes it impossible. This has happened: a review noted that a dirty
  check could miss a change, "not reproduced", and merged. It was real, and
  an unmount could lose uncommitted work.
- **Could not make it happen?** Say what you ran and how often. A
  suspected S1 or S2 then goes to the maintainer as an open question, and
  the maintainer decides before the merge.

## What happens to it

| | This change | Already on `main` |
| --- | --- | --- |
| **S1** | fixed, with a test. No exception | its own issue at once, and tell the owner; the merge goes on. A secret or a scope: [privately](#a-security-finding) |
| **S2** | fixed, with a test; only the owner may accept it open | its own issue; the merge goes on |
| **S3** | fixed; or a maintainer accepts an issue for it | its own issue; the merge goes on |
| **S4** | the author decides, in one line | nothing |

### A security finding

It gives someone access, a secret or a way out of a Sandbox or a scope that
they should not have. **Never describe it in public,** also when only this
change causes it: not in an issue, a comment, a reply, a review report or
record, a commit message, or a test on the pull request.

- **A reviewer** tells the maintainer privately.
- **A maintainer** tells the owner privately. An admin of the repository opens
  a private security advisory on GitHub, and adds the maintainer, and the
  author when the author has to fix it.
- **In public,** write only "one finding, sent privately".
- **It holds the change** by its class like any other finding. Already on
  `main`? Then the advisory takes the place of its issue.
- **Its test** stays on your review Branch and counts there as the test the
  fix needs. It joins the repository once a release has the fix.
- **The pull request itself closes a hole,** and its author did not say so?
  Tell the owner before you go on. In public, the record says only that you
  ran it again and that it holds, without the command or the result.

## Also holds the change

These hold it like an S2, whatever else is right. Only the owner may accept
one open:

- `evidence.py check` that does not answer `PASS`. For a pull request
  [opened before these rules](decide.md#first-look) you may
  [make the evidence](land.md#evidence-only) yourself;
- a test given as proof that passes without the change, or a fix without a
  test;
- a check or a test that was removed, loosened or skipped, with nothing in
  its place;
- a test this change adds or changes that fails now and then: one failure in
  20 runs is a failure. It gets one fix, then it is deleted. An older test that
  also fails on `main` [holds nothing](https://github.com/Ephemeral-AI-Lab/layerfs/blob/main/docs/develop/test-speed.md#what-holds-a-merge);
- a [test you must run](tests.md) that nobody ran;
- a cost the author did not name, or a buffer, cache or queue without a
  limit;
- a public change that the pull request does not name, or that breaks or
  adds something without the owner's approval;
- a retry, or a wait without an end.

## Write it down

So that someone else can repeat it:

```text
S1, this change, seen   src/store/save.rs:120
When:      two saves of the same file at once
Happens:   the second save removes the first one's block; both answer success
Seen by:   test two_saves on Branch review-1234, 3 of 20 runs
Ends as:   fixed in <commit>, with the test two_saves
```

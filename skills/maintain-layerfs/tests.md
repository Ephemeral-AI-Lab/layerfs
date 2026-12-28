# Tests you must run

The author has shown that the change works. These tests look for where it
does not. They are the least a review runs, for an agent and for a
maintainer.

**Contents:** [Every change to code](#every-change-to-code) · [By what the change touches](#by-what-the-change-touches) · [More to try](#more-to-try) · [How to run them](#how-to-run-them) · [When you cannot](#when-you-cannot)

## Every change to code

1. **Undo the change, keep its tests.** Each test that is given as proof of
   the change has to fail. One that passes proves nothing. A test that guards
   what already worked, such as an old use or a cache that must read new
   data, may pass. Its comment or the commit message has to say so: you may not
   have a pull request body to read.
2. **Run the whole test program** of each changed or new test, not only that
   test. With threads, waits or a clock in it: 20 times, beside other tests. Each
   run has its own limit of two minutes, and the first hang or failure ends
   it: that is a finding, not a reason to run it again. Does it fail on `main`
   too? Then it [holds nothing](https://github.com/Ephemeral-AI-Lab/layerfs/blob/main/docs/develop/test-speed.md#what-holds-a-merge).
3. **Break it halfway.** Make one call in the changed code fail or stop.
   Then read what the user is told, and do the same thing again: does it
   work now?

## By what the change touches

Run every row that applies. Applies none? Then pick two from
[more to try](#more-to-try).

| It touches | Run |
| --- | --- |
| merge, Commit, publish or storage | a [random-input test](#a-random-input-test); on SQLite and on PostgreSQL; check that all five turns of the default tests ran on this head |
| locks, threads, waits or connections | two writers on one path; four Workspaces at once; every pooled connection taken while a lock is held; writers that never pause. 20 runs each |
| a mount | the Linux mount proof; the same case over NFS on a Mac; a file that is open while it is renamed or removed; a full disk, and then room again |
| delete, clean-up, restore or unmount | what has to survive is still there and readable; stop it halfway and run it again; a change that arrives while it checks |
| a stored format or an upgrade | open a Store from every earlier release: it is read correctly, or refused |
| a command, option, answer, error code or setting | [compare `layerfs help --json`](../contribute-to-layerfs/guides/public-changes.md#find-every-one) of `main` and of the change; run the old form and the new one, with wrong input too; an older `layerfs` with the new daemon or worker, and the reverse; try to misuse one that deletes, skips a check, takes a secret or leaves the project |
| an answer, a refusal or a report | follow it up to the CLI, the SDK and doctor; a partial answer never looks complete; a success is never told after a failure |
| names, paths or links | a rename, a hard link and a symlink in the way; odd names and line endings; two projects in one Store |
| scopes, secrets or a Sandbox | try to read and write outside; report it privately |
| work for each file, line or request | a copy of the [mini benchmark](../contribute-to-layerfs/guides/mini-bench.md#where-it-runs); empty, one and very many |

### A random-input test

Write it yourself, not from the author's tests. Compare each result with a
simple program that is obviously right. Run each case in both directions
(A into B, B into A). About a minute of cases is enough for a review; print
the seed, so a failure can be repeated.

## More to try

- empty, one, and very many;
- a very large file, and a deep folder;
- the same call twice;
- a call that ends exactly at a limit, and one past it.

## How to run them

- **On your own Branch,** `review-<n>`
  ([a new one for each round](SKILL.md#rules)), in a Sandbox. It is kept as
  the record.
- **Each test program stops after 120 seconds.** Run parts that do not need
  each other side by side.
- **A test that finds a problem joins the pull request** as its regression
  test, inside the [test-time limits](../contribute-to-layerfs/guides/tests.md#limits).
  The others stay on your Branch. A test that shows a
  [security finding](classify.md#a-security-finding) stays there too.
- **Report each one:** the command, how often it ran, and what happened.

## When you cannot

**Work it through in the code instead.** Take the case in its worst order,
follow the lines one by one, and write what you found: the line that keeps
it safe, or a finding. "NOT RUN" with nothing after it is not an answer.

Then write `NOT RUN`, the reason, and who can run it (a Mac cannot run the Linux
mount proof). At P0 and P1 the change does not merge until someone has. At
P2 and P3 the maintainer decides, and says so in the review record.

# Decide on a pull request

Every pull request gets one of four answers. Give it as early as you can: a
quick no is kinder than a slow one, and ten minutes are enough to see that
something is not wanted, was already done, or is too large to read.

**Contents:** [First look](#first-look) · [The four answers](#the-four-answers) · [Small enough to fix](#small-enough-to-fix) · [Reply](#reply) · [Reject](#reject)

## First look

Read the title, the issue, the list of changed files, and the other open pull
requests on the same thing. Run nothing yet. Say its
[type](../contribute-to-layerfs/SKILL.md#pick-the-type) yourself: a title can
be wrong, and a change can be both `fix` and `perf`.

```text
 A pull request comes in. The first line that fits decides
   |
   +-- a draft, or an experiment ------> reply: answer what it asks, or ask
   |                                     what it needs
   +-- already fixed on main, solved --> reject, and say why
   |   better in another one, or not
   |   wanted
   +-- its issue misses the yes -------> reply: the yes comes first
   |   that is needed before code
   +-- too large to read in one go ----> reply: how to split it
   +-- only documentation -------------> read it against the code, merge it,
   |                                     unless it has to wait (below)
   |
   v
 Paperwork, then run it again and look for problems
```

- **Planned for removal.** Decline requests and pull requests to extend the
  features listed in [the removal plan](https://github.com/Ephemeral-AI-Lab/layerfs/blob/main/README.md#planned-removals),
  such as adding a backup provider or a new `machine` option. Cite the plan
  and suggest the replacement. Check what the change does before deciding.
  Review migration fixes, replacement commands, data loss reports and the
  removal itself through the normal process.
- **Not wanted** is not a feeling. The owner said it, in an issue, in the
  policy or when you asked.
- **The yes before code** is the `Implementation approval`
  [rule 2](../contribute-to-layerfs/SKILL.md#rules) asks for. That the owner
  also approves the merge is no reason to stop here.
- **Two open pull requests for the same thing?** Look at both and keep the one
  that solves more of it; if they are equal, the earlier one. Reject the other
  with a link to it, once the kept one is merged. Until then, tell both
  authors.
- **Documentation about something another open pull request changes?** Reply
  that it waits for that one, and look again when it merges: does the text
  still hold? If the other one has stopped moving, merge text that is true
  today. An owner-only document (every `AGENTS.md`, `docs/policy/`) still
  needs the owner's approval.
- **The code it changes is gone from `main`,** not only moved or renamed?
  Reject it, and invite the author to do it again on the new code.
- **It closes a security hole?** Tell the owner first
  ([how](classify.md#a-security-finding)).
- **Its issue is closed?** Find out why first. When nothing says it, ask the
  owner.

**Too large** is what the review policy's
[reviewable size](https://github.com/Ephemeral-AI-Lab/layerfs/blob/main/docs/policy/code-review.md#reviewable-size)
says, or more than one topic: parts that could each be merged without the
other. Name the parts and their order. What cannot be split, such as a
format migration, is read as it is.

**Opened before these rules,** on 2026-12-27 or earlier? Missing
paperwork does not stop its review; the yes before code and the size still
do. The old type names count
(`bug`, `new feature`, `optimization`), and what is missing goes into the same
comment as what you found.

## The four answers

After [running it again](maintainer-review.md#3-run-it-again) and
[looking for problems](find-problems.md):

```text
 What did you find?
   |
   +-- nothing that holds it, and -----> 1. MERGE
   |   the paperwork passes
   |
   v
 Is the idea right, and does the code go the right way?
   |
   +-- no -----------------------------> 4. REJECT, with the reason
   | yes
   v
 Are all the problems small enough to fix yourself?
   |
   +-- yes ----------------------------> 2. FIX it on the pull request,
   |                                        have the fix reviewed, MERGE
   +-- no -----------------------------> 3. REPLY: one comment, everything
                                            it needs

 Before 1, 2 and 4: does the owner decide this one? --> ask first,
 also for a REJECT at first look
```

**The owner decides** every P0, what is on the policy's
[list](https://github.com/Ephemeral-AI-Lab/layerfs/blob/main/docs/policy/code-review.md#gate-risks-when-the-owner-approves),
and a [cost](costs.md#limits) over a maintainer's limits. Bring the change
already looked at, with your answer; until the owner has spoken, tell the
author only that it is with the owner. A question in a pull request that only
the owner can answer goes to the owner too.

## Small enough to fix

Fix it yourself when **all** of these are true, for all the fixes together:

- you can say the cause and the fix in one sentence each;
- it stays in the files the pull request already changes, and keeps its
  design; a new test or a line of documentation may go elsewhere;
- it changes no public name, no stored format and no lock, and adds no
  dependency;
- it is about 50 lines or less, without the tests.

Four cases beside that:

- **It conflicts with `main`?** `main` moves fast, so this is nobody's fault.
  Solve a small conflict yourself: one where it is clear what each side
  wants, and both can stay. It does not count toward the 50 lines. When both
  sides changed the same logic, or it touches a stored format or a lock,
  [reply](#reply): the author knows best which one is right. Nothing else to
  fix? Then it is [evidence only](land.md#evidence-only). You cannot push to
  it? Then it is a reply too.
- **You cannot push to it** (`maintainerCanModify` is false)? If the problem
  holds the change, put your patch in the reply. If it does not, merge, and
  land the fix in a pull request of its own.
- **A missing `perf/` script** is the author's to write. You may write it
  instead when you want the change enough. Without one, it does not merge.
- **The evidence** for the change and your fix together
  [is yours to make](land.md#fix-on-the-pull-request).

**Small is about the fix, not about the harm.** Lost data with a two-line fix
is small to fix. A misleading name used in forty files is not.

Then [fix it on the pull request](land.md#fix-on-the-pull-request). The author
keeps the credit. When the review of your fix keeps finding more, count it all
together: over the limits above, it is a reply.

## Reply

One comment, once, with everything. The author should be able to finish from
it without asking. Use [templates/reply.md](templates/reply.md):

- what is good, and that you want it; when the owner has to say yes first,
  say that instead;
- each problem with its [class](classify.md#a-finding), and how to see it: the
  command, or the test you wrote;
- what you would do, when you know;
- missing paperwork, in the same comment;
- what you did not check, so nobody takes the rest as reviewed.

**If you found it with a test, give them the test.** Never for a
[security finding](classify.md#a-security-finding): write "one finding, sent
privately".

**Something missing already stops the merge,** such as a `perf/` script? Read
it, reply with what you found, and say that the run comes with the next
version.

## Reject

Reject when the author would have to start again, not only continue:

- the problem does not exist on `main`: it does not show with the author's own
  steps, you asked, and nobody could show it;
- a `perf` change gains nothing: your run on the author's kind of mount and
  system shows no gain, you asked, and the author cannot show one either;
- it needs something LayerFS does not do: another concurrency model, a retry
  that hides a failure, a buffer without a limit, a wrong answer for speed;
- the code does not do what it says, and repairing it means writing it
  again;
- it was fixed already, another pull request solves it better, or it was
  declined before.

Close it with [templates/reject.md](templates/reject.md): the reason with
what you ran or read, and what you would accept instead. A
[security finding](classify.md#a-security-finding) is not described there.
When the problem is real, its issue stays open. The policy says
[what happens to its branch](https://github.com/Ephemeral-AI-Lab/layerfs/blob/main/docs/policy/code-review.md#removing-branches);
one in the author's own fork is theirs.

```bash
gh pr close <pr> --repo Ephemeral-AI-Lab/<repo> --comment "$(cat <scratch>/reject.md)"
```

- **Never reject** for missing paperwork, for being behind `main` or in conflict with it, for style,
  or because you could not run it. Those are a reply.
- **Not sure between reply and reject?** Reply.
- **New facts from the author?** Look again. If you still disagree, the owner
  decides.

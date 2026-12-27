# Public changes

People, scripts and agents depend on what they can see and call. A name is
easy to add and hard to take back. So a public change needs a yes, whatever
its type: the review policy calls it `risk:public`.

**Contents:** [What is public](#what-is-public) · [The class](#the-class) · [When it needs a security review](#when-it-needs-a-security-review) · [What it brings](#what-it-brings) · [Find every one](#find-every-one)

## What is public

- a command, an option or an argument of `layerfs`, and its default;
- a call of the SDK or the Node package, an MCP tool, or the MCP profiles a
  tool is in;
- a field of an answer, an error code, an exit code;
- a setting a user can set, such as `LAYERFS_CALLER`.

## The class

Take the first line that fits:

| Class | What changes | Who says yes |
| --- | --- | --- |
| **breaks** | something released is removed or renamed; its default or its meaning changes; input that worked as the docs say is refused | the owner, before code |
| **adds** | a new command, call, MCP tool, option, answer field, error code or setting | the owner, before code |
| **differs** | the same names, but another output, exit code or moment of refusal | whoever approves its tier, in the review; for a `{change}`, the owner, before code |
| **wording** | only the text of a help line or a message; its type is `{correctness}`, as the text is in the code | the normal review; not `risk:public` |

- **The owner says yes on the issue,** with an `Implementation approval`.
  A `{correctness}` fix that needs a new field or error code asks there too.
- **A fix that stops harm does not break.** Input that lost data or gave a
  wrong answer did not work. Refusing it now is **differs**, and does not
  wait for the owner.
- **What no release has yet** may still be renamed or removed, within what
  was approved. It is none of these classes, and it belongs to the type and
  the issue that added it.
- **What the docs do not promise,** such as the order of rows, can still be
  something a script relies on. Changing it is **differs**, and the type
  stays what it was.
- **breaks** and **adds** are at least tier P1, also when only `api/`
  changes.
- **The type stays what it is.** The type says why; the class says what
  users notice.

## When it needs a security review

Add `risk:security` to the `Tier:` line when the change lets someone do one
of these that they could not do before:

- delete or overwrite something, or skip a check, such as `--force`;
- pass in a password, a key or a URL;
- read or write a path outside the project;
- run a command, open a network port, or give a Sandbox more access.

Then a reviewer also tries to misuse it. What they find is reported
[privately](../SKILL.md#rules).

## What it brings

In the [public change block](../templates/pr-block/public.md) of the pull
request. **differs** needs only 2, 6 and 7, and the comparison
[below](#find-every-one).

| | What | Detail |
| ---: | --- | --- |
| 1 | the need | why no command or option of today can do it |
| 2 | the exact form | name, default, answer and errors; the old one beside it when there was one |
| 3 | every way in | CLI, SDK, Node and MCP: changed, or left out on purpose |
| 4 | old with new | an older `layerfs` with a newer daemon or worker, and the reverse: it works, or it is refused with a clear message |
| 5 | a safe default | **adds** only: without the new option, nothing changes |
| 6 | tests | it works; wrong input is refused; the old use still works, or is refused with the new form named, if there is one |
| 7 | the docs | help text and call pages, in the same pull request |

## Find every one

The CLI, the SDK, Node and MCP follow one table of calls, and `layerfs`
prints it. Compare it for a build of `main` and of the change:

```bash
<main build>/layerfs help --json > <scratch>/main.json
<change build>/layerfs help --json > <scratch>/change.json
diff <(jq -S . <scratch>/main.json) <(jq -S . <scratch>/change.json)
```

Every difference belongs in the block. The table shows names, not values: it
does not hold defaults, accepted values, error codes, exit codes, settings, or
what an answer means. A changed default leaves it the same, so look for those
in the diff.

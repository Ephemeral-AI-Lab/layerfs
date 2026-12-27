# {change}

It works as intended, and it should work differently: a renamed option, a
new default, a command that goes away.

- **Today's behaviour is wrong,** or the docs promise something else? That
  is [{correctness}](correctness.md).
- **LayerFS can do something it could not do before?** That is
  [{feat}](feat.md). A new name for what a release already does is a `{change}`, and
  so is a new default together with the option that brings the old one back.

## Before coding

- **Open the issue and wait for the owner.** Build nothing until the owner
  posts an `Implementation approval` on it, then stay within the approved
  scope ([issue](../contribute/issue.md#a-change)).
- **Say who uses it today,** and what they have to change. "Nicer" is not
  enough: someone's script stops working for it.

## Bring

Beside what [every change brings](../SKILL.md#pick-the-type):

| What | Detail |
| --- | --- |
| the old and the new behaviour, with real output | [type block](../templates/pr-block/change.md) |
| what a [public change](../guides/public-changes.md) brings | nearly every `{change}` is one |
| a way over for people who use the old form | a removed name is refused, and the refusal names the new one; keeping both is the owner's choice. A new default or output cannot refuse anything: say how to get the old behaviour, or that it is gone |
| a line for the release notes | what changed, and what to do |
| the changed tests | each changed expected value listed with its reason |

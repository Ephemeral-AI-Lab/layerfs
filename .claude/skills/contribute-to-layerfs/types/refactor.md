# refactor

Cleaner code, with the same behaviour and the same speed.

## Before coding

Say in the issue what is hard today, and what becomes easier. "Nicer" is
not enough: name the change it makes possible or the mistake it prevents.
For the issue's evidence, run the existing tests of that part on `main` under
the tag.

## Bring

Beside what [every change brings](../SKILL.md#pick-the-type):

| What | Detail |
| --- | --- |
| the existing tests, passing | no check weakened; each deleted test listed, with what still covers it |
| the layout before and after | a `diff` block in the listing format of the root `AGENTS.md`; it counts as the diagram, and the table below it says what got easier |
| moves in their own git commit | before any other change; the trailers go on the last commit |

A change in behaviour found on the way is a separate issue of its own type.

# {correctness}

LayerFS does something wrong: a wrong result, lost data, a crash, a hang,
memory that grows without limit, or a wrong refusal or message.

## Before coding

- **Reproduce it on `main`,** inside LayerFS under the tag, with the
  smallest sequence of calls that shows it ([issue](../contribute/issue.md)).
  No approval is needed once it is confirmed, unless the fix
  needs something that waits for the owner at any type, such as a new option
  or error code ([rule 2](../SKILL.md#rules)).
- **Find the cause before the fix.** Write it in one sentence: which code
  does what, and when.
- **Look for the same mistake nearby.** A cause often has several callers.

## Bring

Beside what [every change brings](../SKILL.md#pick-the-type):

| What | Detail |
| --- | --- |
| a test that fails without the fix | run it on the code before the fix, and say that it failed there |
| the cause and the fix | [type block](../templates/pr-block/correctness.md) |
| a timeline [diagram](../guides/diagrams.md#order-and-waiting) | when two things clash: two writers, a stop during a write |
| what its case needs | [below](#the-case-decides-the-rest) |

Tests check results. They never check time or memory, which depend on the
machine. An exact count, such as "this read makes two round trips", is
allowed. New tests stay inside the [test time](../guides/tests.md).

## The case decides the rest

| Case | Also bring |
| --- | --- |
| a wrong result | the smallest input, with expected and actual output |
| lost or damaged data | a test with random inputs, and how to find a Store that is already damaged |
| two things clash, or a hang | a timeline diagram, and a test that forces that order every time |
| a stop or crash halfway | a test that stops at each step, then opens the Store again |
| memory or a file that grows forever | a test that the new fixed limit holds, and the memory at two sizes |
| a wrong refusal or message | the old and new text, and what the user should do next |

## Keep out

A speedup found on the way is a second issue, so the fix does not wait for
measurements.

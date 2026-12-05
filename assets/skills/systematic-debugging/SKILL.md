---
name: systematic-debugging
description: Find root causes with a reproduce-isolate-verify loop
version: 1.0.0
metadata:
  d-agent:
    category: engineering
    tags: [debugging, testing, investigation]
---

# Systematic Debugging

## When to Use
Use for any bug where the cause is not already proven: failing tests, crashes, flaky behavior, wrong output, performance regressions, or "it works on my machine" reports.

## Procedure
1. **State the observable.** Write one sentence: expected behavior vs actual behavior, with the exact command/input. If you cannot reproduce it, that is the first problem to solve.
2. **Get a minimal reproduction.** Shrink the input, test, or script until removing anything makes the bug disappear. Save it as a file or a one-line command so every later step is comparable.
3. **Read the failure, not just the symptom.** Capture the full error, stack trace, exit code, and relevant log lines. Locate the first frame in *your* code, not the last frame in a dependency.
4. **Form one falsifiable hypothesis.** Example: "The parser returns None because the header regex requires a trailing slash." Predict what will change if the hypothesis is true.
5. **Test the hypothesis with the smallest probe.** Add a temporary assertion/log, run a focused test, or call the function directly. Do not change production behavior yet.
6. **Fix the cause.** Change the smallest surface that removes the cause. Avoid drive-by refactors while the bug is unproven.
7. **Prove it.** Re-run the minimal reproduction, then the nearest broader test suite. Add a regression test that fails without the fix.
8. **Report the mechanism.** Say what was wrong, why it produced the symptom, and what prevents recurrence.

## Pitfalls
- Changing several things at once destroys the ability to attribute the fix.
- "It started working" without a mechanism is not a fix; keep digging or label it as unverified.
- A passing test that never exercised the bug is false confidence. Verify the test fails on the old code.
- Environment failures (missing binary, bad credential, wrong version) are setup issues, not durable code lessons.

## Verification
- The minimal reproduction now passes.
- The regression test fails when the fix is reverted.
- The broader suite is clean, and the final report names the root cause rather than replaying the investigation.

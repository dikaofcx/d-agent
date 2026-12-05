---
name: test-driven-development
description: TDD loop: failing test, minimal fix, refactor, verify
version: 1.0.0
metadata:
  d-agent:
    category: engineering
    tags: [testing, tdd, quality]
---

# Test-Driven Development

## When to Use
Use for behavior changes, bug fixes, new functions, or refactors where a test can express the desired contract. Skip only for pure formatting or generated files.

## Procedure
1. **Read the existing test layout.** Match the project's framework, file naming, fixtures, and assertion style. Find the nearest test that exercises similar behavior.
2. **Write one failing test.** Assert the user-visible contract, not private implementation details. Use a name that states the behavior (`rejects_expired_token`, not `test_auth_2`).
3. **Run it and watch it fail for the right reason.** A compile error or missing fixture is not a valid red state; fix the harness first.
4. **Implement the smallest change that passes.** Do not build for imagined future tests. Keep the diff narrow.
5. **Run the focused test, then the nearest suite.** Investigate any unrelated breakage before proceeding.
6. **Refactor with the test green.** Remove duplication and improve names without changing behavior. Re-run after each meaningful step.
7. **Add edge coverage only where risk is real.** Boundaries, empty input, error paths, concurrency. Avoid duplicating the same assertion under different names.

## Pitfalls
- Writing the test after the implementation and calling it TDD hides whether the test can actually fail.
- A test that asserts a mock was called instead of asserting the outcome passes even when the wiring is wrong.
- Flaky time, randomness, network, or ordering must be injected, not slept around.
- Do not weaken an existing assertion just to make a change pass; explain the contract change first.

## Verification
- The new test fails on the pre-fix code and passes after it.
- The focused suite and the broader affected suite are green.
- No test depends on wall-clock timing, external network, or execution order unless explicitly marked.

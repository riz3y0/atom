---
name: atom-test
description: Tests that catch real bugs. For adding, fixing or planning a test suite.
---

# Tests that earn their keep

A test is worth having if it fails when the behaviour breaks and stays green when only the code inside changes.

## What to test

1. Read the existing tests first. Use their framework, helpers, naming and folder.
2. List behaviours, not functions: "expired tokens are refused", not "test validate()".
3. Order by risk: money, data loss, security and code that changes often come first. Skip trivial getters and the framework itself.
4. For each behaviour take the normal case, the edges (empty, one, limit, limit + 1, duplicate, malformed, non-ASCII) and each way it can fail.
5. For a bug, write the test that reproduces it before the fix, and see it fail.

## How to write one

- Three parts: set up, act, check. One action per test.
- The name says the situation and the result: `refuses_an_expired_token`.
- Check outcomes the caller can see: return values, stored state, sent messages. Not private calls or their order.
- Compare against exact values you worked out by hand. Don't compute the expected value with the same logic as the code.
- Keep the important input visible in the test. Hide only the noise in helpers.
- Several inputs with one rule: use a table of cases. A rule that holds for all inputs (round trip, order, no crash): use a property test.

## Keep them reliable

- No real network, clock, or randomness. Inject the time, fix the seed, use a local fake server.
- Each test makes its own data and cleans up, and passes alone and in any order.
- Wait for a condition with a limit. Never sleep and hope.
- Fake only what you don't control: network, time, payment. Use the real thing for your own code, and a real database when queries matter.

## Prove the test works

Break the code on purpose, see the test go red with a message that explains the problem, then put the code back. A test that has never failed has proved nothing.

## Never

- delete, skip or loosen a failing test to get a green run
- change an expected value without knowing why it changed
- chase a coverage number with tests that check nothing

Finish by running the new tests and the file they live in, and report the counts you saw.

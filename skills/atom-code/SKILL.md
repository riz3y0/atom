---
name: atom-code
description: Clear, correct, beautiful code. For new features, modules and non-trivial changes.
---

# Code worth keeping

Good code is correct first, then obvious, then short. A reader who has never seen it should understand it in one pass, and it should look like the rest of the project wrote it.

## 1. Before you write

1. Read the file you will change and one neighbour that does something similar. Copy its naming, error handling, layout and test style.
2. Search for a helper that already does the job. Reuse beats rewriting. The standard library beats a dependency.
3. Say the behaviour to yourself in one sentence: inputs, output, what happens on failure. If you can't, you are not ready to write it.
4. Choose the data shape first. The right structure makes most of the logic disappear.

## 2. Shape

- One function, one job, one level of detail. If you need "and" to describe it, split it.
- Handle the odd cases first and return early. Keep the main path at the lowest indentation.
- Keep decisions apart from effects: compute what to do in plain functions, then do the I/O at the edge.
- Make wrong states impossible to express: an enum instead of two booleans, a parsed type instead of a raw string.
- Parse and validate once, where data enters. Trust it after that.
- Pass what a function needs as arguments. Avoid hidden globals and shared mutable state.
- Three similar lines are better than a premature abstraction. Extract when the third real use shows up, or when a name would explain the code.

## 3. Names

- Name things for what they mean, not how they are stored: `expires_at`, not `ts2`.
- Booleans read as questions: `is_empty`, `has_access`, `should_retry`.
- Functions that act are verbs, functions that answer are nouns. Use the same word for the same idea everywhere.
- Short scope, short name. Wide scope, full name. Put units in the name when the type doesn't carry them: `timeout_ms`.

## 4. Errors and edges

- Never swallow an error. Handle it, add context and pass it on, or stop.
- An error message says what failed, on which input, and what to do about it.
- Walk through these for each change: empty, one, many, very large, missing, duplicate, malformed, non-ASCII text, zero and negative numbers, off-by-one at both ends, called twice, called at the same time, interrupted halfway.
- Release what you open, on the failure path too. Put a timeout on everything that waits on the outside world.

## 5. Comments

Code says what. Comments say why: a constraint, a trade-off, a surprising fact, a link to the bug. Delete comments that restate the line below them. Never leave commented-out code, a `TODO` without a reason, or notes about how the edit was made.

## 6. Signs of careless code

Remove these before you finish:

- helpers with one caller that hide nothing, options nobody sets, layers that only forward
- `data`, `info`, `manager`, `util`, `handle`, `process` as whole names
- a catch-all that logs and continues, or a default that hides a bug
- copy-pasted blocks that differ in one value
- casts, `any`, `unwrap` or `!` used to silence the compiler
- a check for something that cannot happen
- changes to lines the task did not need

## 7. Finish

1. Read your diff as a reviewer. Can any line go? Does any name lie?
2. Update every caller, type, test and doc the change touches.
3. Add a test that fails without your change, if the project has tests.
4. Run the project's formatter, linter and the narrowest test that covers the change.

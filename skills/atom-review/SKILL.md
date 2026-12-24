---
name: atom-review
description: Review a diff, branch or PR for real defects. Findings ranked, with evidence.
---

# Review that finds what matters

The product of a review is a short list of true problems. Ten nitpicks hide the one bug.

## Steps

1. **Learn the intent.** Read the description, the issue and the commit messages. What should be different afterwards?
2. **Get the diff.** `git diff BASE...HEAD` for a branch, `git diff HEAD` for local work. Include new files.
3. **Read around it.** For each changed function, read all of it and its callers. Most bugs sit where the new code meets the old.
4. **Trace.** Take one normal input and one nasty input, and follow them through the new code line by line.
5. **Look for what is missing:** a caller not updated, a case not handled, a test, a migration, a doc.
6. **Prove each finding.** Name an input or a sequence that goes wrong. Run it if you can. If you can't show it, drop it or call it a question.

## Where to look, in this order

1. **Correct:** wrong condition, off-by-one, null, stale state, swallowed error, broken promise to existing callers.
2. **Safe:** untrusted input reaching a shell, query, path or page; missing permission check; secrets in code or logs.
3. **Data:** can it lose, corrupt or duplicate something if it stops halfway or runs twice?
4. **Concurrent:** check-then-act, shared state without a lock, an await in between.
5. **Resources:** leaks, missing timeouts, unbounded growth, a query inside a loop.
6. **Tests:** would they fail if the change were wrong?
7. **Clarity:** only where it would mislead the next reader.

Leave formatting to the formatter and taste to the author.

## Report

Worst first, one entry each:

> **[high] src/auth.rs:42: expired tokens are accepted.** `<=` should be `<`, so a token that expires now still passes. Fix: compare with `<`.

- **high:** breaks behaviour, loses data or opens a hole. Must be fixed.
- **medium:** wrong in a case that will happen.
- **low:** worth doing, not blocking.

End with one line: safe to merge or not, and what you did not check. If you found nothing, say so plainly. Don't invent findings to fill the list, and don't change the code unless you were asked to.

---
name: atom-refactor
description: Restructure code without changing behaviour. For cleanups, splits and migrations.
---

# Change the structure, keep the behaviour

## Before

1. Say what gets easier afterwards. If you can't name it, don't refactor.
2. Find every use: callers, tests, reflection, config, docs, other languages, public API.
3. Make sure tests cover the behaviour. If not, first write tests that record what it does today, odd parts included.
4. Run them. Start only from green.

## During

- Take small steps that each compile and pass: rename, extract, move, inline. Check after each.
- Never mix a refactor with a behaviour change. If you find a bug, note it and leave it, or fix it separately.
- Let the tools do it: use language-server references for renames and the compiler's errors as your to-do list.
- Large migration: add the new way beside the old one, move callers over in groups, then delete the old way. Finish it; two ways of doing one thing is worse than either.
- Keep public names, formats, error types and ordering that others rely on. If one must change, say so.

## Worth doing

- Split a function that mixes levels of detail, or a file with two unrelated jobs.
- Replace flags and strings with types, and nested conditions with early returns or a table.
- Remove dead code, layers that only forward, and duplicates that always change together.
- Move logic next to the data it works on.

## Not worth doing

- A new pattern for one case. An interface with one implementation. Merging code that only looks alike.
- Restyling files you don't otherwise touch.

## After

Same tests, unedited except for names and imports, all green. The diff should read as moves and renames. Report what is simpler now, in one or two sentences, and any behaviour that did change.

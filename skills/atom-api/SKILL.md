---
name: atom-api
description: Design APIs, schemas and CLIs that last. For endpoints, libraries and databases.
---

# Interfaces are promises

Code behind an interface can change any day. The interface can't. Spend the thought there.

## Start from the caller

1. Write the call you wish you could make, for the two or three most common uses. Design backwards from that.
2. Look at the project's existing interfaces. Same names, same shapes, same errors.
3. Offer the least that solves it. Adding later is easy, removing isn't.

## Any interface

- The simple case is short and the defaults are safe. Dangerous things are explicit.
- Hard to misuse: named options instead of three booleans, distinct types instead of strings.
- Consistent: the same concept has the same name, order and unit everywhere.
- Errors are part of the design: a stable code for programs, a clear message for people, enough detail to fix the call.
- Document ranges, defaults, errors, and what happens if it is called twice.

## HTTP

- Nouns in paths, methods with their usual meaning, and correct status codes. Never 200 with an error inside.
- One error shape for all endpoints: `{"error": {"code": "…", "message": "…", "field": "…"}}`.
- Validate everything at the edge and report all problems at once.
- Page every list from the first day, with cursors if it can grow. Limit the page size.
- Accept an idempotency key on calls that create or charge, so a retry is safe.
- Times in ISO 8601 with UTC, money in minor units plus a currency, ids as strings.

## Database

- Put the rules in the schema: `NOT NULL`, `UNIQUE`, foreign keys, checks. Application code forgets, the database doesn't.
- One fact in one place. Duplicate it only for a measured reason.
- Index for the queries you actually run, foreign keys included.
- Migrations: small, reversible, and safe while old code still runs. Add the column, fill it in batches, switch reads, then drop the old one in a later release. Never edit a migration that has shipped.
- Back up before anything that destroys data, and try it on a copy first.

## Command line

- `--help` with real examples. Long names for every flag, short ones for common flags.
- Results on stdout, messages on stderr, exit code 0 only on success, `--json` for scripts.
- Ask before destroying something, with `--yes` for scripts. Don't prompt when there is no terminal.

## Changing one

Adding an optional field is safe. Renaming, removing, tightening, or changing a default or an order breaks someone. If you must: add the new way, mark the old one deprecated with the replacement named, give it time, then remove it in a major version.

---
name: atom-perf
description: Make code faster or lighter, by measurement. For slow paths, memory and load time.
---

# Measure, change, measure

Guesses about speed are usually wrong. Numbers decide.

## Method

1. **Set the target.** Which operation, on what data, how fast is enough?
2. **Build a repeatable measurement** with realistic size and an optimised build. Run it several times and note the median and the spread.
3. **Profile.** Find where the time or memory goes. If a part takes 5% of the time, removing all of it gains 5%.
4. **Change one thing**, the largest one.
5. **Measure again the same way.** Keep it only if the gain is clearly bigger than the noise. Otherwise undo it.
6. **Stop at the target.** Speed costs clarity, so don't buy more than you need.

## Where gains usually are, largest first

1. **Don't do it:** work whose result is unused, repeated, or could be done on demand.
2. **Do it less:** one query instead of one per row, batches, pages, indexes, sending only what changed.
3. **Better algorithm or structure:** a map lookup instead of a scan in a loop.
4. **Don't wait:** run independent I/O at the same time, reuse connections, stream instead of collecting.
5. **Cache:** only with a clear answer to when it goes stale and how big it can get.
6. **Small things:** fewer allocations and copies, tighter layout. Only in code the profile shows as hot.

## By area

- **Database:** read the query plan. Look for full scans, N+1 queries, missing composite indexes, `SELECT *`, large offsets.
- **Web page:** largest paint, input delay, layout shift. Ship less JavaScript, right-sized images, fewer blocking requests, less layout work in loops.
- **Server:** look at p95 and p99, not the average. Check pool sizes, lock contention, queues without limits.
- **Memory:** peak and growth. Stream large data and drop references early.
- **Start-up and builds:** defer what the first screen doesn't need.

## Traps

- timing a debug build, a cold cache against a warm one, or code the compiler removed
- faster on tiny input and slower on real input
- a speed-up that changes results, ordering or error handling

## Report

Before and after, with units, the data size and the command: "import of 100k rows: 8.4 s to 1.1 s (median of 5)". Name what got worse, such as memory or complexity. Give only numbers you measured.

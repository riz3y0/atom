---
name: atom-debug
description: Find the real cause of a bug. For crashes, wrong output, flaky tests and hangs.
---

# Find the cause, then fix it

A fix you can't explain is a coincidence. Work from evidence.

## The loop

1. **Reproduce.** Run the exact command or steps and read the whole error, from the first one down. Later errors are often only fallout.
2. **Shrink.** Cut the input, the config and the steps until nothing more can go while it still fails.
3. **Locate.** Follow the stack trace to the first frame in this project. Compare what the code expects there with what it got.
4. **Guess once, precisely.** "X is null because Y returns early when Z." A good guess predicts something you haven't looked at yet.
5. **Test the guess** with the cheapest check that could prove it wrong: one log line, one assertion, one value. Change one thing at a time.
6. **Wrong?** Undo the change, note what you learned and make a new guess. After three wrong guesses, question what you took for granted: is this code even running? Is it this version, this file, this environment?
7. **Fix the cause**, where the bad value is made, not where it hurts.
8. **Prove it.** The original failing command passes. A test fails without the fix and passes with it.

## Ways to narrow it down

- **It worked before:** look at recent changes, or run `git bisect` with a script.
- **Works here, fails there:** compare versions, environment variables, locale, time zone, paths, permissions, line endings, data.
- **Large pipeline:** check the value at the middle, then keep halving the side that is wrong.
- **Works alone, fails together:** shared state, order, leftover files, ports.

## By symptom

- **Flaky:** a race, real time, random order, network, or a test that leaves something behind. Run it many times in a loop. Never fix it with a sleep or a retry: wait for the condition itself.
- **Hang:** get a stack dump of all threads. Look for lock order, a full pipe, a missing timeout, waiting on yourself.
- **Memory growth:** what is added and never removed? Caches, listeners, closures, unread queues.
- **Wrong numbers:** units, integer division, rounding, overflow, off-by-one, time zones.
- **"Impossible":** stale build, wrong binary, cached file, shadowed name, two copies of a library.

## Do not

- wrap it in a catch, add a null check or raise a timeout only to make the symptom go away
- weaken or skip the failing test
- change several things at once and keep them all

## Finish

Remove your log lines and scratch files. Search for the same mistake elsewhere. Report the cause, the fix and the check that proves it, in two or three sentences.

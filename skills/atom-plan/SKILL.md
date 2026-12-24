---
name: atom-plan
description: Break a big or vague task into steps that work. For multi-part builds and rewrites.
---

# From a big request to finished work

## 1. Pin down the goal

- Write what will be true when it is done, as things you can check: "`atom export` writes a CSV with these columns".
- List what the request says, what it implies, and what is out of scope.
- For each gap pick the sensible default and note it. Ask only if a wrong guess would destroy something or waste the whole job.

## 2. Look before deciding

Map the parts of the code involved. Find the closest existing feature and how it is wired in. Find the riskiest unknown and settle it first with a small experiment.

## 3. Cut it up

- Each step ends in something that runs and can be checked. Prefer a thin slice through all layers over one finished layer.
- First slice: the smallest version that works from end to end. Then widen it.
- Order by dependency, then by risk. Hard and uncertain things go early.
- Three to eight steps. Record them with `todo`, one outcome per item: "login refuses expired tokens", not "work on auth".

## 4. Work through it

1. Take one step. Finish it, including its check. Mark it done. Take the next.
2. If a step turns out different, change the plan and say so. Don't widen the scope silently.
3. Keep the project working between steps.
4. Hand work to other agents only when the parts are large and touch different files. Give each the goal, the paths, the limits and what to report. Check the combined result yourself.

## 5. Close it

Go through the original request sentence by sentence. For each: done and seen working, or named as not done. Report the outcome first, then decisions the user should know about, then what is left.

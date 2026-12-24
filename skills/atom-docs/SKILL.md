---
name: atom-docs
description: Docs people can use. For READMEs, guides, references, changelogs and comments.
---

# Documentation that answers the question

People come to docs in the middle of doing something. Get them to the answer and let them leave.

## 1. Know which kind you are writing

Keep these apart; mixing them is why most docs fail.

- **Tutorial:** a beginner follows it from start to finish and succeeds. One path, no options.
- **How-to:** someone with a goal needs the steps. Title it with the goal: "Rotate an API key".
- **Reference:** exact facts to look up. Complete, uniform, dry.
- **Explanation:** why it works this way, and the trade-offs.

## 2. Check every fact

1. Read the code before you describe it. Take names, flags, defaults and paths from the source, never from memory.
2. Run each command and example. Paste the real output.
3. If you could not check something, leave it out or say so.

## 3. README order

1. What it is and who it is for, in one or two sentences with no slogans.
2. A picture or a short example of it working.
3. Install: one command that can be copied.
4. The smallest useful example, with its output.
5. The common tasks, then links to the rest.
6. Requirements, limits, licence.

Someone should have it running within a minute of opening the page.

## 4. Writing

- Lead with the answer, then the detail. Put the condition before the instruction: "On Windows, run…".
- Address the reader as "you" and use the present tense and active verbs.
- One idea per sentence. One term per thing, everywhere.
- Say exact things: "stops after 60 seconds", not "after a while".
- Cut "simply", "just", "easily", "powerful", "seamless", "robust" and any sentence that would suit another project.
- Numbered lists for steps in order, bullets for sets, tables for comparing several things by the same attributes, prose for reasoning.
- Headings that tell you what is there when you only skim them.

## 5. Examples

- Complete enough to paste and run, with imports and realistic values.
- Show the expected result. Mark placeholders clearly: `YOUR_API_KEY`.
- One example per idea, simplest first. Never put a real secret in one.

## 6. Comments and API docs

First line: what it does, from the caller's side. Then only what the signature can't show: units, ranges, errors, side effects, thread safety, who owns what. Explain why, not what.

## 7. Changelogs

Write for users, newest first, grouped as Added, Changed, Fixed, Removed. Say what they will notice, not which file changed. Put breaking changes at the top with the exact step to migrate.

## 8. Finish

Fix every other place that repeats the fact you changed. Check links and anchors. Then read it as a newcomer: is there a step you assumed?

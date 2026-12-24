---
name: atom-git
description: Clean commits, branches, PRs, conflicts and recovery, without losing work.
---

# History others can read

## First, always

Run `git status` and `git diff` (and `git diff --staged`). Know which changes are yours. Changes you didn't make belong to the user: don't stage, stash, revert or reformat them.

Commit, push, tag or open a PR only when asked.

## Commits

1. One commit, one idea, and it builds. Stage by path, never `git add -A` without having looked.
2. Read `git log --oneline -10` and match the project's style.
3. Subject: imperative, under about 60 characters, no full stop: "Refuse expired tokens". It says what the change does, not which files.
4. Body, if needed: why, and what a reader couldn't guess. Link the issue.
5. Check the staged diff for secrets, debug output, build products and large files.
6. If a hook fails, fix the cause. Don't use `--no-verify`.

## Pull requests

Title like a commit subject. Then: what changes for the user, why, how you checked it, and anything risky. Keep it small. If it does two things, open two.

## Conflicts

1. Understand both sides: `git log --merge -p -- FILE`.
2. Keep the intent of both. Don't just pick a side.
3. Lock files and generated files: take one side and generate them again.
4. Search for leftover `<<<<<<<` markers, build, and run the tests before you continue.

If it goes wrong: `git merge --abort` or `git rebase --abort`.

## Recovery

- Look before you act: `git reflog` has almost everything that was ever committed.
- Undo a published commit with `git revert`. Undo a local one with `git reset --soft HEAD~1`.
- Bring back one file: `git restore --source=COMMIT -- PATH`.
- Before anything risky, make a branch: `git branch backup/NAME`.

## Ask first

These destroy work or rewrite what others have: `push --force` (if approved, use `--force-with-lease`), `reset --hard`, `clean -fd`, `checkout -- .`, `branch -D`, rebasing a shared branch, deleting a remote branch or tag.

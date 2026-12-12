# Atom roadmap

Atom should make it easy to understand what the model is doing, interrupt it, review its work, and pick up where you left off.

Start with **01 · Live tool dashboard**. It makes the scheduler visible and gives the next four features a shared place to show progress, failures, budgets, and pending edits.

## What already exists

The local development build has native multi-tool calls, a batch fallback, file checkpoints, verification history, plugins, model routing, project memory, a command palette, detached sessions, previews, and a context inspector. Build on those features. Some are newer than the published binaries.

The commands and shortcuts below are proposals unless described as existing behavior. Keep the default experience useful without Python, code mode, a background service, or a separate UI.

## First five updates

### 01 · Live tool dashboard

**User story** — I ask Atom to investigate a bug. I can see which searches finished, which files it’s reading, and why an edit is waiting.

- [x] Give each model response a round ID. Track each call’s provider ID, internal ID, parent batch, position, tool, short description, and start and finish times.
- [x] Show queued, waiting for approval, running, succeeded, failed, denied, skipped, and cancelled states. Explain waits in plain language, such as “Waiting for the edit to parser.rs”.
- [x] Collapse a group into one transcript row by default. Show completed count, elapsed time, and the first failure. Keep the model’s original call order as results arrive.
- [x] Add a scrollable tool view to Ctrl+P. Let Enter expand a call, show sanitized arguments and output, and jump to a related diff or diagnostic.
- [x] Add cancellation for individual calls where the underlying operation supports it. Keep Esc as the way to interrupt the whole turn. Show when cancellation is still pending.
- [x] Keep completed groups readable after resume. Store summaries and output references once. Avoid duplicating large tool results in session files.
- [x] Make narrow terminals, reduced motion, monochrome mode, and long file paths first-class cases.

**Start in** [src/agent.rs](src/agent.rs) with `Exec`, `Job` and `Ev`, then [src/agent/batch.rs](src/agent/batch.rs), [src/tui.rs](src/tui.rs) and [src/tui/panel.rs](src/tui/panel.rs).

**Note (2026-12-12)** — `Ev::Tool` now carries the round and marks a start; `Ev::Call` reports calls that aren't running (queued with a reason, approval, denied, skipped, cancelled). Each call stays its own transcript item, so the workspace pane and previews still find it; a `Kind::Group` row summarizes rounds of two or more calls, and Ctrl+E expands them. Collapsed groups also hide diffs, which matters for 05. Per-call cancellation needs a cancel flag per call in `Exec::spawn`, since tools share the turn's flag today. Narrow widths and monochrome have tests; `ATOM_REDUCED_MOTION=1` turns spinners and shimmer into still marks. `x` in `/tools` cancels one running tool call through a per-call flag that `run_call` links to the turn's flag; `task` subagents still stop only with the turn. After a resume, groups are rebuilt from the saved messages (results clipped to 4,000 characters), so session files hold nothing twice.

**Done when** a group of eight calls can finish out of order while the user keeps typing. A failed call is easy to find, and each provider call receives exactly one correctly paired result.

### 02 · Recovery from failed calls

**User story** — If one search times out, Atom keeps successful results and retries only the missing work. If an edit fails, it explains what changed before trying again.

- [x] Introduce structured failure categories for invalid input, missing tools, stale files, timeouts, rate limits, permission denial, interruption, and unknown outcomes.
- [x] Return a short explanation and one useful next action to the model. Keep the original error available in the tool view.
- [x] Retry transient, read-only failures with a small attempt limit, backoff, and cancellation. Honor provider retry delays and avoid stacking retries across layers.
- [x] Never automatically replay a command, plugin, write, or remote mutation after an uncertain outcome. Inspect the resulting state first.
- [x] Treat denial and interruption as final decisions. Preserve completed siblings. Mark calls that never started as skipped.
- [x] For stale edits, show the changed region and request a fresh read before preparing a replacement.
- [x] Detect repeated failures using the tool, normalized inputs, and error category. Stop repeating the same plan and explain the blocker.
- [ ] Offer “Retry failed reads” in the dashboard. Record the retry as a new attempt attached to the original call.

**Start in** [src/agent.rs](src/agent.rs), [src/api.rs](src/api.rs), [src/tools.rs](src/tools.rs) and [src/http.rs](src/http.rs).

**Done when** one temporary failure in a mixed group can recover without repeating successful work or bypassing an approval.

**Note (2026-12-12)** — Categories live in [src/agent/recovery.rs](src/agent/recovery.rs). Advice is appended only to what the model reads; the tool view keeps the original error. Command, plugin, MCP and subagent failures are never classified, because their output is the program's, not atom's. Read-only calls (grep, glob, symbol, fetch, search, read) retry twice on timeouts, rate limits and dropped connections. A stale `edit` shows the current lines where it lands and may then be sent again; a whole-file `write` still needs a real read. "Retry failed reads" in the dashboard is still open.

### 03 · Incremental repository index

**User story** — I open a large repository and immediately get useful file search, symbols, and context. Editing one file doesn’t trigger a full rescan.

- [ ] Share one workspace index across the file picker, repository map, symbol fallback, and context suggestions.
- [ ] Start with an in-memory path index. Add a versioned cache in Atom’s data directory after measuring cold and warm starts.
- [ ] Track relative path, size, modification time, content fingerprint, language, symbols, and imports. Store only the information each feature needs.
- [ ] Refresh changed files after successful edits, restores, renames, and deletions. Detect external changes on demand and reconcile after branch switches.
- [ ] Use separate identities for Git worktrees. Support ordinary directories without Git.
- [ ] Respect ignore rules, avoid symlink loops, and skip binary files, generated trees, oversized files, and sensitive files by default.
- [ ] Keep scanning off the rendering thread. Serve partial results while indexing and prefer live language-server answers when available.
- [ ] Add `/index status`, `/index rebuild`, and `/index clear`. A corrupt cache should cost one rebuild.
- [ ] Measure startup, peak memory, search latency, and refresh time on small, medium, and large repositories. Publish the fixture and measurement method.

**Start in** [src/repomap.rs](src/repomap.rs), [src/lsp.rs](src/lsp.rs), [src/tools.rs](src/tools.rs) and [src/tui/workspace.rs](src/tui/workspace.rs).

**Done when** changing one source file updates search and symbol results without rereading unrelated files, and switching branches removes stale entries.

### 04 · Task budgets and cost controls

**User story** — I can give a refactor a spending limit, walk away, and know Atom will pause before starting more paid work.

- [ ] Add task limits for estimated spend, input and output tokens, elapsed time, tool rounds, and concurrent workers. Support session defaults and per-task overrides.
- [ ] Show a compact budget indicator only when a limit is active. Expand it with `/budget` or the existing cost view.
- [ ] Separate actual provider charges, local estimates, cache savings, and unknown prices. Never silently treat unknown pricing as free.
- [ ] Include retries, compaction, subagents, and parallel trials in the parent task’s usage. Reserve a share before starting concurrent workers.
- [ ] Use remaining limits when selecting a model and setting output caps. Explain why routing skipped a candidate.
- [ ] Warn near the limit. Pause before the next request when the budget is exhausted and offer to extend, switch models, summarize, or stop.
- [ ] Preserve limits across detach, reconnect, resume, and crash recovery. A fork should explicitly show whether it shares the original budget.
- [ ] Explain that an in-flight request can exceed an estimate. Provide a strict mode that pauses when the next request cannot be priced reliably.

**Start in** [src/api.rs](src/api.rs), [src/agent.rs](src/agent.rs), [src/agent/intelligence.rs](src/agent/intelligence.rs), [src/team.rs](src/team.rs) and [src/race.rs](src/race.rs).

**Done when** a user can see what consumed a budget and resume a paused task without losing results or paying twice for completed work.

### 05 · Interactive diff review

**User story** — Atom proposes a change across five files. I accept three files, reject one, and edit a single hunk in the last file before anything lands.

- [ ] Add an opt-in review mode that stages proposed file changes in memory or a private temporary directory.
- [ ] Show a file list, additions and deletions, diagnostics, and a unified diff. Offer side-by-side comparison when the terminal is wide enough.
- [ ] Support accepting or rejecting a hunk, a file, or the whole proposal. Let the user open a proposal in their configured editor.
- [ ] Show creations, deletions, renames, binary files, and permission changes explicitly. Require whole-file decisions where hunk selection would be misleading.
- [ ] Remember the original file fingerprint. If the file changed during review, show the conflict and preserve the user’s edits.
- [ ] Apply accepted changes through the existing checkpoint and stale-file protections. Report exactly what reached disk if an operation fails partway through.
- [ ] Return accepted, rejected, and modified paths to the model. Prevent it from silently proposing the same rejected change again.
- [ ] Distinguish tests run on a proposal from tests run on the final accepted files. Invalidate outdated evidence and offer to rerun relevant checks.
- [ ] Make the scope clear. Direct shell commands and third-party tools can change files outside the review buffer.

**Start in** [src/tools.rs](src/tools.rs), [src/agent.rs](src/agent.rs), [src/tui.rs](src/tui.rs) and [src/tui/workspace.rs](src/tui/workspace.rs).

**Done when** a user can review a multi-file change, keep selected hunks, preserve unrelated local edits, and undo the accepted change as one checkpoint.

## Next · Make everyday work faster

### 06 · Smarter native scheduling

**Note (2026-12-12)** — Approved calls wait in a queue in the model's order and start as soon as nothing they touch is busy; a call never overtakes an earlier one on the same file, command slot or search. Identical grep, glob, symbol, fetch and search calls in one response run once. Reads aren't merged, because the read memo already answers a repeat with a short note. Group rows show `N× parallel` once settled.

- [ ] Distinguish a model response, a group of calls, and an individual attempt throughout the UI and session history.
- [x] Let an independent call start when an earlier queued call is waiting on a different file. Preserve ordering for shared resources and global barriers.
- [ ] Allow configurable concurrency limits per provider and tool class. Keep eight as the initial global ceiling.
- [x] Coalesce identical in-flight reads. Return results to every original call ID, including calls inside a native batch.
- [x] Track queue time separately from execution time. Show how much overlap actually happened.
- [ ] Add a model capability cache for native parallel calls, streaming arguments, structured inputs, images, and context limits. Invalidate it on endpoint or model changes.
- [ ] Reject ambiguous or incomplete tool streams before executing mutations. Keep fixtures for interleaved arguments, missing indices, repeated IDs, provider retries, and truncated responses.
- [ ] Explore an explicit dependency graph for calls with known inputs. Keep data-dependent work in later model responses until the data exists.
- [ ] Keep native batching independent of Python. Preserve per-call approvals, tool restrictions, checkpoints, and ordered results.

### 07 · Cleaner terminal experience

- [ ] Add a compact mode that shows the question, current action, important decisions, and final result. Let users expand everything else.
- [ ] Give the workspace pane tabs for files, changes, diagnostics, and running tools. Support resizing, keyboard focus, and jumping to a line.
- [ ] Cache file contents and highlighted rows in the workspace pane. Avoid disk reads and full syntax highlighting on every frame.
- [ ] Add a searchable transcript with next and previous match, filters by tool or file, and a shortcut back to the latest message.
- [ ] Rank Ctrl+P results by exact match, recent use, and current context. Show shortcuts beside actions and preserve drafts on cancel.
- [ ] Show disabled plugin commands in search with a clear explanation and a route to review the plugin.
- [ ] Make queued prompts editable and reorderable. Clearly distinguish “send next” from “interrupt and send now”.
- [ ] Make keybindings configurable and detect collisions with terminal shortcuts and plugin commands.
- [ ] Add a small first-run walkthrough that disappears after the first successful turn and can be reopened from Help.

### 08 · Better previews

- [ ] Let the model present several related artifacts in one gallery. Navigate with arrows and keep the original prompt intact.
- [ ] Add a recent previews list so users can reopen a dismissed result without another model request.
- [ ] Support line ranges, highlighted sections, image zoom, Markdown tables, JSON folding, and readable CSV previews.
- [ ] Add follow mode for logs and a refresh toggle for local files and development servers.
- [ ] Show the source and origin of each preview. Distinguish model-written Markdown, local files, command output, and remote content.
- [ ] Keep terminal previews lightweight. Offer an explicit browser action for pages that require JavaScript.
- [ ] Let users choose whether models may open previews automatically, ask first, or only suggest them.
- [ ] Keep display access separate from model access. Opening a preview must never silently attach its contents to a request.

### 09 · Time Machine and session recovery

- [ ] Show a before-and-after diff before restoring a file or turn. Highlight files changed manually since the checkpoint.
- [ ] Add named checkpoints, redo, and a way to branch from an earlier turn into a separate worktree.
- [ ] Preserve file permissions and handle symlinks, deletions, and renames consistently. Explain anything that cannot be restored.
- [ ] Make a restore recoverable if the process exits halfway through. Keep the original checkpoint until the restore succeeds.
- [ ] Track changes made outside Atom’s file tools where practical. Label untracked shell side effects honestly.
- [ ] Add a session recovery screen with the last completed step, unfinished work, pending approvals, and stale verification results.
- [ ] Add configurable retention and a storage usage view for sessions, checkpoints, previews, logs, indexes, and trial worktrees.

## Next · Make the model more useful

### 10 · Context inspector and project memory

- [ ] Show a breakdown of system instructions, tool schemas, project memory, pinned items, conversation, attachments, and outstanding results.
- [ ] Explain why each file or memory entered context. Show estimated tokens saved before dropping an item.
- [ ] Support pinning a file range, symbol, decision, or test failure. Mark pins stale when their source changes.
- [ ] Allow selection and removal of individual tool outputs while preserving provider call and result pairing.
- [ ] Preview the next request after pruning and compaction, with sensitive content hidden by default.
- [ ] Give memories a source, date, scope, and edit history. Offer a review queue for inferred conventions and recurring mistakes.
- [ ] Add project-level controls to disable learning, clear learned counters, export decisions, or forget a repository.
- [ ] Keep workspace facts separate from global preferences. Never learn credentials from prompts, environment variables, or tool output.

### 11 · Model selection and routing

- [ ] Show provider, context window, supported inputs, tool capabilities, and price confidence in the model picker.
- [ ] Add favorites and recent models. Let users compare two models without changing the session default.
- [ ] Explain routing decisions with the candidates considered, estimated cost, observed latency, and context requirement.
- [ ] Track time to first token separately from total response time. Distinguish short answers from long reasoning requests.
- [ ] Account for prompt cache loss before switching models. Avoid oscillating between models during a task.
- [ ] Keep routing opt-in and limited to explicitly selected models. Require permission before sending project data to another provider.
- [ ] Add a provider diagnostics command that can distinguish missing credentials, unreachable endpoints, unsupported parameters, and exhausted quotas without printing secrets.
- [ ] Support named profiles for quick questions, implementation, review, and local-only work.

### 12 · Verification that follows the code

- [ ] Associate each check with the exact files and content fingerprints it tested. Explain why a result went stale.
- [ ] Separate compiler diagnostics, linting, targeted tests, full suites, and manual observations.
- [ ] Suggest the smallest useful test after an edit using touched symbols, imports, and previous successful commands.
- [ ] Keep a failure summary with the first useful error, source location, relevant output, and a link to the full log.
- [ ] Offer “rerun failed checks” with a command preview. Never invent passing evidence from an old run.
- [ ] Include skipped checks and remaining uncertainty in exports and handoffs.

## Later · Extend the harness

### 13 · Parallel trials and agent coordination

- [ ] Bring trial setup and result comparison into the terminal. Let users choose candidate count, models, strategies, time limits, and a benchmark.
- [ ] Replace blanket auto-approval with explicit permission profiles for trial workers. Explain shared host access and Git metadata.
- [ ] Run the benchmark against the untouched baseline. Report regressions, repeated timings, task cost, changed files, and test results for each candidate.
- [ ] Compare candidate patches side by side and send the selected changes through interactive review.
- [ ] Support cancelling a single worker, retrying a failed candidate, and preserving useful partial results.
- [ ] Detect overlapping agent edits early and show ownership in the workspace pane.
- [ ] Add safe cleanup for abandoned worktrees. Show unsaved changes and require confirmation before discarding them.
- [ ] Make handoffs small and structured with goals, decisions, changed files, failed attempts, and remaining work.

### 14 · Plugin ecosystem

- [ ] Add a searchable plugin browser with installed, enabled, disabled, and update-available states.
- [ ] Show manifest diffs, source URLs, pinned revisions, and requested capabilities before installing or updating.
- [ ] Let users trust a plugin for one session or one project. Keep third-party code disabled until explicitly enabled.
- [ ] Add a project plugin lockfile for reproducible setups. Opening a repository must never silently activate its plugins.
- [ ] Expand declarative themes with semantic colors, contrast validation, live previews, and a reset action.
- [ ] Add optional hooks for verification, errors, and session completion. Keep notifications separate from hooks that execute code.
- [ ] Provide a manifest validator, an offline test command, compatibility guidance, and examples for prompts, themes, tools, and notifications.
- [ ] Report plugin startup time, failed commands, and naming conflicts without breaking the rest of the session.

### 15 · Detached work and automation

- [ ] Show task title, project, elapsed time, active model, approval state, and latest result in `atom background list`.
- [ ] Add optional desktop notifications for completion, failure, and approvals. Keep the default quiet.
- [ ] Support reconnecting after terminal resize, multiple read-only viewers, and explicit transfer of input control.
- [ ] Investigate native Windows detached sessions using the platform’s pseudo-console support.
- [ ] Make interrupted sessions resumable after reboot. Never silently replay an in-flight command.
- [ ] Add machine-readable progress events for scripts with stable IDs, timestamps, status, usage, and result summaries.
- [ ] Keep automation permissions explicit. A disconnected terminal must never count as approval.

## Ongoing engineering work

### 16 · Performance and dependencies

- [ ] Track cold start, time to first usable input, idle CPU, peak memory, binary size, and rendering latency on each supported platform.
- [ ] Maintain full and minimal builds. Document which features disappear when image decoding is disabled.
- [ ] Keep the core usable with an empty PATH. Detect optional Git, shell, Python, search, clipboard, and language-server tools only when needed.
- [ ] Inspect dependency changes by total build cost and runtime requirements. Reuse existing libraries before adding another stack.
- [ ] Bound memory for large diffs, long-running logs, media, and streaming responses. Spill large outputs to private files and load visible ranges on demand.
- [ ] Move network downloads, plugin discovery, indexing, and heavy rendering off the input thread.
- [ ] Split growing modules by responsibility as features move into them. Keep one scheduler, one permission policy, and one source of tool definitions.

### 17 · Reliability and privacy

- [ ] Add deterministic local provider fixtures for every supported wire protocol. Cover multi-call responses, interruptions, malformed arguments, rate limits, and disconnects.
- [ ] Exercise the terminal at narrow widths, with CJK text, emoji, pasted control characters, disabled color, and reduced motion.
- [ ] Keep test input inside isolated pseudo-terminals and temporary home directories. Never send input to the user’s desktop.
- [ ] Redact credentials from diagnostics, tool summaries, exported transcripts, and crash reports. Make exports reviewable before sharing.
- [ ] Harden file operations around concurrent edits, symlink changes, permission errors, disk exhaustion, and interrupted writes.
- [ ] Add a local `atom doctor` report for installation, configuration, terminal support, optional tools, provider connectivity, and storage usage.
- [ ] Keep diagnostics local unless the user chooses to share them.

### 18 · Releases and documentation

- [ ] Keep the README short, with one-line installers, a first prompt, model switching, and one useful demo.
- [ ] Move advanced guides and troubleshooting to the manual. Link each command to the feature it explains.
- [ ] Generate the command and shortcut reference from the same definitions used by the terminal.
- [ ] Clearly separate released features from development builds. Keep installer versions, checksums, and release notes in sync.
- [ ] Add a release checklist covering clean installation, upgrades, rollback, session migration, and platform-specific smoke tests.
- [ ] Record short demos for parallel calls, diff review, model-driven previews, and recovery. Label scripted provider responses clearly.

## Picking up the work

Take one numbered section at a time. Start with the smallest end-to-end feature a user can try. Keep existing sessions readable, avoid changing unrelated working-tree edits, and document any new permissions or external dependencies. Mark individual items complete as they land. Leave a short note under the section if a design decision changes what comes next.

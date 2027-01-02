# Atom manual

[Install Atom](../README.md#install) · [Keyboard shortcuts](#using-it) · [Configuration](#configuration) · [Development](#development)

Runs on Linux, macOS and Windows; CI builds and tests all three and keeps the binaries as artifacts. Building from source needs a Rust toolchain with edition 2024. Optional: `rg` (ripgrep) for faster search (atom has a built-in fallback), Python 3 for the python tool, `sqlite3` for OpenCode sessions.

| | Linux | macOS | Windows |
|---|---|---|---|
| Commands run in | bash | bash | Git Bash if installed, else PowerShell |
| `sudo` in commands | one pkexec prompt, then passwordless for the session | macOS password dialog | – |
| Config | `~/.config/atom` | `~/.config/atom` | `%APPDATA%\atom` |
| Claude Code login | `~/.claude` | Keychain | `~/.claude` |

## Providers

`atom login` shows your current setup and lists what it finds on the machine. It checks the choice by listing its models, then makes it the default or adds it next to your current one, keeping the rest of your config. Choices:

- **Claude Code login** (your subscription). Note that using it outside Claude Code may break Anthropic's terms.
- **Google / Antigravity subscription** (Google sign-in). If the `agy` (Antigravity CLI) is already signed in, atom reuses that login instead of asking again — on Linux from the GNOME keyring, on macOS from the Keychain, or from `~/.gemini/oauth_creds.json` — and prints the account it found. Models are whatever the installed CLI reports (`agy models`); a configured model it no longer offers falls back to `gemini-4-neon-high` with a note.
- **API keys** in the environment: Anthropic, OpenAI, OpenRouter, Groq, DeepSeek, Mistral, Gemini, xAI, Together, Fireworks, Cerebras, Moonshot, Z.ai, DashScope, NVIDIA, Hugging Face.
- **ChatGPT subscription** (OpenAI sign-in, the same flow as `codex login`). If the Codex CLI is already signed in with ChatGPT, atom uses `$CODEX_HOME/auth.json` (default `~/.codex/auth.json`) in place and writes refreshed tokens back to it, so Codex stays signed in too. Otherwise `atom login` opens the browser and stores the tokens in atom's config dir (`chatgpt.json`). Requests go to the Codex backend (`chatgpt.com/backend-api/codex`) over the Responses API.
- **Providers configured in OpenCode** and Codex's API key.
- **Local servers**: Ollama, LM Studio, llama.cpp, vLLM.
- **Any OpenAI-compatible endpoint** by URL.

All providers' models are in one `/model` list: pick a name and atom switches to the provider that has it (`provider:model`, for example `ollama:qwen3:8b`, picks one explicitly). Context windows are discovered per model (providers' `/models`, local servers reporting what they actually loaded, and a built-in table), and a bigger reported window always wins over a smaller `context_window` in `config.json`. For OpenAI models, atom natively supports `/v1/responses` (`previous_response_id` continuation and `reasoning.encrypted_content` continuity across turns, with automatic fallback to `/chat/completions`; configurable via `--wire auto|responses|completions`).

## Using it

| Key | |
|---|---|
| `Ctrl+P` or `/palette` | fuzzy search actions, mods, settings, models and saved sessions. Enter opens a view or loads a command for review |
| `F3` or `/timeline` | [restore a file or rewind edited turns](#time-machine) |
| `F4` or `/workspace` | [open the split view](#workspace-and-previews) |
| `F2` or `/status` | inspect recent checks, touched files, plan, checkpoints and usage. Scroll with arrows or Page Up/Down, then press Esc to return |
| `/tools` (also in `Ctrl+P`) | every tool call of the session with its state and timing. Enter shows a call's arguments, output, diff and diagnostics; `f` jumps to the next failure; `x` cancels one running call (Esc still interrupts the turn); `o` opens the call's file in the workspace |
| `ctrl+r` | search recent prompts. Type to filter, use ↑/↓ to select, Enter to edit, or Esc to keep your draft |
| `enter` | send; while busy, queue (queued messages go together as one) |
| `ctrl+enter` / `alt+s` | send everything queued now: a running command moves to the background, a generating model is interrupted (`alt+s` works without Kitty keyboard support) |
| `ctrl+x` | pop the last queued message back into the editor |
| `esc` | interrupt |
| a question from the model | `↑/↓`, an option's number or the wheel selects and Enter answers; a click answers at once. Just type to write your own answer (it can start with a digit). `PgUp`/`PgDn` scroll a long question, Esc declines it. Your draft comes back afterwards |
| `ctrl+b` | move a running command to the background |
| `ctrl+c` twice, `ctrl+d`, `/exit` | quit; with background jobs running atom asks: keep them running (they go on writing their logs), stop them, or stay |
| `shift+tab` | toggle auto-accept for tool calls |
| `ctrl+e` / `alt+e` | expand or collapse tool outputs, diffs and call groups (`ctrl+e` when input is empty, `alt+e` anytime) |
| `ctrl+o` | expand reasoning |
| `ctrl+v` | paste a clipboard image |
| `ctrl+t`, `/voice` or a click on 🎤 | dictate: atom listens until you press `ctrl+t` or Enter, then types what you said at the cursor for you to check and send. Esc cancels. See [Speech to text](#speech-to-text) |
| `ctrl+g` or `/enhance [text]` | optional prompt enhancer: your current model rewrites the draft into a task atom can finish in one go (goal, files, what done looks like, how to verify, independent steps), using the project layout, past checks and the last few messages. The rewrite replaces the draft for you to review and send; `ctrl+g` again restores yours, or cancels while it's working |
| click | what lights up under the mouse can be clicked: tool calls, groups and reasoning unfold, and menus, lists, answers, the scrollbar, the model's name and the keys named on screen work too. Everything has a key as well |
| drag over the transcript | select text (a double-click takes one word); it's copied when you release, without gutters and line numbers (`ctrl+c` copies it again). Hold Shift while dragging to use your terminal's own selection instead |
| `/copy` | copy the last reply; `/copy code` its last code block, `/copy output` the last tool output, `/copy all` the conversation. In `/tools`, `c` copies the selected call's output |
| `ctrl+y` | yank text killed with `ctrl+u`/`k`/`w` or `alt+d` |
| `@file` | fuzzy-complete workspace file paths |
| `!cmd` | run a shell command yourself; its output joins the next turn |

The Graphite interface opens with a rotating Braille atom that leans towards the mouse, spins up when you click it and rests after half a minute without use. Turn on `reduced_motion` in `/settings` (or set `ATOM_REDUCED_MOTION=1`) to skip the entrance, gliding, fading, menu slide and gradual text reveal, and to show running calls with a still mark instead of a spinner. Terminals without 24-bit colour get the nearest colours they have, and `NO_COLOR=1` turns colour off. Atom renders syntax-highlighted Markdown, aligned tables, line-numbered background-tinted diff cards (with inline LSP diagnostic and caller-impact highlights), and live header badges for verification status (`✓ verified` / `● unverified`) and active LSP servers (`⌘ lsp`). Approval prompts show diff previews and flag dangerous commands (disabling Enter and Always).

Commands: `/status`, `/tools`, `/model`, `/effort`, `/fast`, `/compact`, `/prune`, `/slim`, `/clear`, `/resume`, `/fork`, `/undo` (`/rewind`), `/checkpoints`, `/copy`, `/export`, `/diff`, `/review`, `/map`, `/lsp`, `/memory`, `/jobs`, `/cost`, `/search`, `/agents`, `/swarm`, `/providers`, `/mcp`, `/settings`, `/login`, `/help`.

- `/settings` lists every setting with its saved value: type to search, Enter flips a toggle or edits a value, Del goes back to the default. `/settings KEY VALUE` changes one directly (`/settings lsp off`). Changes are saved to `config.json` ([keys](#configuration)) and apply at once, or say that they need a restart. Flags and environment variables win over saved values.
- `/prune` instantly masks stale old tool outputs with zero API calls (lossless on disk).
- `/slim [auto|on|off]` switches context diet mode: `auto` (default — cache-aware, prunes the turn the provider's cache goes cold or degrades, and slim-mines uncached providers), `on` (`slim`, always pruning stale/old tool outputs), or `off` (`cache`, strict append-only).
- `/review` runs an adversarial review of your current git diff for bugs, edge cases, and broken callers.
- `/lottery` spins a slot machine over every chat model you can use and switches to the winner if you press Enter.
- `/map [query]` shows a PageRank-ranked repository map of key files and symbol signatures.
- `/lsp` inspects active/detected language servers and current diagnostic counts.
- `/memory` lists persistent project lessons learned for the current repository.

From the shell: `atom -c` continues the last session here, `atom -r [ID]` picks or resumes a session, `-m provider:model` and `--effort LEVEL` override model and reasoning effort, `--wire auto|responses|completions` selects the OpenAI wire protocol, `--sandbox` isolates shell commands and `python` inside an OS sandbox (`bwrap` on Linux / `sandbox-exec` on macOS), `--no-lsp` disables the built-in LSP client, `--slim` starts in aggressive context-diet mode, `atom -p "prompt"` runs once and prints (reads piped stdin; add `--json` for structured output), `atom models` lists models across all configured and discovered providers, `atom mcp` lists MCP tools, and `atom serve` / `atom pair` / `atom unpair` connect machines (below).

## Workspace and previews

Press **F4** at 84 columns or wider. The right pane follows recent file tools and shows the latest read, write or edit with available diagnostics. Use `/workspace src/main.rs` to watch the beginning of a specific text file under 1 MB. Press F4 again to close it. At smaller widths Atom gives the conversation the whole screen.

Open `/preview README.md` for rendered Markdown or `/preview http://localhost:3000` for readable page text. Web previews fetch the URL without running JavaScript. The default build renders PNG, JPEG, GIF and WebP directly in the terminal. Set `NO_COLOR=1` for a monochrome preview. Local previews accept files up to 8 MiB. Run a program with `!command` and use `/preview` without a path to scroll through the last completed shell output.

### Ask a model to show you something

In an interactive session, ask “Show me a preview of README.md” or “Open the workspace beside our chat.” Models with tool support can call `present` to display a workspace file, web page, inline Markdown, the last shell output, the split workspace, session status, timeline or context overview. Web requests use the usual approval flow. If another view is open, close it with Esc first.

The tool returns whether the view opened. It does not send its contents back to the model. The model can separately read files or fetch URLs with its existing tools. The display tool cannot approve actions, restore files or activate plugins. Detached sessions support it when you attach. Print mode and subagents cannot open views.

## Time Machine

**F3** opens edited turns with their prompt, tracked files and checks recorded after edits. Select a file to restore its contents from before the turn. This also creates a backup you can reverse with `/undo`. Select the turn itself to rewind through that turn and all newer checkpoints. Press Enter and then **y** to confirm, or Esc to cancel.

Restoring can overwrite later manual edits. A file created in the selected turn disappears when restored. Only changes captured by Atom’s file tools have checkpoints. Shell commands and other external changes may be missing. After compaction, Atom can restore files even when it can no longer rewind the corresponding messages.

## Models and memory

Use `/route FAST STRONG` with two or more exact model IDs from the current provider in ascending order of capability. Atom weighs prompt length and keywords, model order, estimated rates, observed request duration and available context. Unknown windows use a conservative 16K estimate. If nothing fits, the current model stays selected. This is a heuristic and model costs can vary. Choose a model manually or use `/route off` to stop routing.

Use `/remember builds Use the locked dependency graph` to save a project decision and `/forget builds` to remove it. Check `/memory` to review decisions, detected formatter files and recurring check outcomes. Atom counts passes and failures for a small list of common commands such as `cargo test`. These counters live alongside project memory outside the checkout and omit arguments and command output. New sessions use the accumulated patterns.

### What a model knows about models

Every model is told which model it is, its context window, price, training cutoff and whether it reads images, and it sees the price and context window of the models it can hand work to. The facts come from a table built into atom (`src/models.tsv`, made from [models.dev](https://models.dev) by `python3 scripts/models.py`) that recognizes a model under the names different providers give it. What a provider reports itself wins over the table.

### Small models

A model with 14 billion parameters or fewer, going by its name (`qwen3.5:0.8b`, `llama-3.1-8b-instruct`), gets a short prompt with plain steps and an example of each call, and fewer tools: up to 4 billion only the basic ones. Set `"model_tier"` in `config.json` to `"tiny"`, `"small"` or `"full"` when the name doesn't say it or you want it otherwise.

For every model, atom repairs calls whose meaning is clear: another agent's names for tools and arguments (`file_path` for `path`), small JSON mistakes, numbers sent as text, and complete calls written as text. A repaired call needs the same approval as any other. A call that was cut off never runs.

## Context inspector

Use `/context` to see estimated token counts, pinned instructions and numbered messages. Inspect the assembled system prompt with `/context system`, tool schemas with `/context tools` and individual messages with `/context 4`. Providers may transform the request, and the next turn can trigger pruning or compaction.

- `/pin Keep the CLI backwards compatible` keeps an instruction across compaction and session resume. Use `/unpin 1` to remove it.
- `/drop 4` replaces tool outputs in message 4 with a placeholder while preserving tool call IDs. Check the current numbers first. Copies in backups, logs or earlier provider requests remain.

## Detached sessions

Run `atom background lab`, then `atom attach lab`. Send a prompt and press **Ctrl+B** followed by **d** to leave Atom running. Reattach with the same command. Use `atom background list` to see sessions or `/exit` inside a session to stop it. Approval prompts wait for you. Linux and macOS use a built-in session host and a private Unix socket. One terminal can attach at a time. Press Ctrl+B twice to send Ctrl+B to Atom. Sessions created with the earlier tmux backend remain accessible through `tmux -L atom attach -t atom-lab`. The Windows fallback requires tmux.

## Parallel trials

From a clean Git repository root, run `atom race --auto 'cargo test --locked' 'Improve parser error messages'`. **Both workers auto-approve tools and can spend API credits.** Use trusted projects and commands only. Worktrees separate files but share host access and Git metadata.

Atom starts two workers with different strategies on detached worktrees at the same commit, with mods disabled. It runs your benchmark sequentially on each changed candidate and reports duration, exit result and patch size. Benchmark commands that change the candidate invalidate it.

Use `atom race show ID` to reopen the report. Inspect the numbered logs, benchmark outputs and patches in the directory it prints. Run `atom race apply ID 2` to apply a passing candidate to the original clean checkout at the same commit. Review new files with `git status`. The trials remain available for inspection. After saving any wanted changes, remove each trial with `git worktree remove --force PATH` using its numbered worktree path. This discards its uncommitted changes.

## Tools

### Multiple calls in one response

Ask Atom to “read the manifest, find the parser tests and search for callers together.” A model can issue those calls in a single response. Atom runs up to eight independent operations concurrently and returns results in request order. Calls that share a file queue behind conflicting edits. Shell commands run in order. When a later step needs a result, such as a path from a search, the model can use the next response.

For models that emit only one tool call per response, the native `batch` tool accepts 2–8 calls to `read`, `grep`, `glob`, `symbol`, `edit`, `write`, `patch`, `files`, `bash`, `fetch` or `search`. Each has its own result, approvals and checkpoint behavior. Denial stops remaining unscheduled work. Previously completed changes stay in place. Both approaches work without Python or code mode.

### Tool reference

The model calls dedicated tools directly: `map` (the whole codebase, a folder or a topic on one page), `read`, `grep`, `glob`, `symbol`, `edit`, `write`, `patch`, `files`, `bash`, `elevate`, `job`, `todo`, `memory`, `fetch`, `search`, `ask`, `task`, `agent`, `make_tool`, `settings`, and `python`.

- **Reading, symbols and edits:** `read` handles files, directories, surgical `symbol:` spans and batched `paths`; a long file ends with an outline of its definitions. `symbol` is a zero-dependency built-in LSP (`definition`, `references`, `hover`, `diagnostics`, `symbols`, `outline`) with a PageRank repo-map fallback. Language servers that run a project's own code (rust-analyzer, typescript-language-server, zls) start after the first approved edit, or at once with `--yolo`; until then `symbol` uses the built-in index. `edit` checks that the file was read and hasn't changed on disk since, and attaches fresh post-edit LSP diagnostics plus cross-file caller impact warnings when a public signature changes.
- **Big repositories:** in a project with at least 200 source files or 500 KB of source, the system prompt tells the model to start with `map` instead of opening and searching files, then to read only the line ranges it gives. `map` reads up to 4,000 source files at once. Past that it says how many it left out and names their folders, so the model can map them one at a time.
- **Running things:** `bash` runs detached, with no terminal and no stdin (anything that reads input sees end of input, so nothing blocks on a prompt; `ask` is the way to ask the user). Long commands move to the background and report when they finish; only a bare `sleep` poll and a command that would kill atom or its own shell are refused. Checking a background job with `job` never blocks: it returns the output printed since your last check plus the status (`running` / `exited`), so the agent can look, decide, and keep working — the job pushes its result when it finishes.
- **Root:** `elevate` runs a command as root. The first call asks for your password once in a desktop dialog (pkexec) and installs a session `NOPASSWD` rule; every later `elevate` (and any `sudo` inside bash) then runs with no prompt, and the rule is removed when atom exits. If atom is killed, the rule expires after 24 hours (on a sudo that supports `NOTAFTER`).
- **Python:** a persistent session, like a notebook — variables and imports survive between calls, the value of the last expression is shown, and matplotlib figures come back as images. Every script runs under a real time limit (`timeout`, default 60 s): one that outlives it is interrupted with a `Timeout` error, on Unix the variables it set are usually kept (Windows restarts the interpreter), and the UI never sits on a hung call.
- **Web, planning, people:** `fetch`, `search`, `todo`, `memory` (persistent per-repo lessons surfaced in context) and `ask`.
- **Self-tuning and delegation:** `settings` (effort, model, compaction point, output cap, read size, subagent model), `make_tool` (turns a repeated command sequence into a project tool `my_<name>`), `task` (subagent, optionally forked or in the background) and `agent` (teams). Fresh subagents think at `medium` effort at most unless the call asks for more, get a shorter prompt and only the tools they may use, described briefly. Agents that start together share one cached prompt. A fork drops old tool output and thinking from its copy of the conversation when that costs less than re-reading all of it (never with `context_mode` `cache`). Reports over 8,000 characters reach the main agent shortened, with the whole text in a file in the scratchpad.
- **Swarms:** `/swarm TEXT` lets the main agent lead other agents on one big job. It looks at the job, asks how many agents may work at once with the number it recommends first, and you pick one or type your own. No agent starts before that, and never more than your number work at once: the others wait for a free place. It starts them with the same `agent` and `task` tools as always, keeps a piece of the work for itself, and checks the outcome. `/swarm 20 TEXT` sets the number right away (256 at most), and with 1 the main agent does the job alone. Closing the question takes the recommended number. While auto-accept is off, the agents can only read. The number holds until you send something new while no agent is at work. `/swarm` shows who does what, `/swarm stop` stops them all.
- **MCP:** servers from your config, over stdio or streamable HTTP. Big servers sit behind one `mcp` tool so their schemas don't ride along in every request.

### What asks first

Without auto-accept, atom asks before anything that changes the machine or sends data out: commands, edits, `python`, `fetch` and `search`. Defining or removing a tool with `make_tool` asks and shows the command, and so does each `my_*` call, with its values filled in.

Reading is free inside the project (the whole repository when you start in a subfolder), the scratchpad, this session's transcript and your installed skills. It asks for:

- a path anywhere else, including through a link in the project
- files that usually hold credentials, such as `.env`, `.netrc`, `*.pem`, `id_ed25519`, `.git/config` or anything in `.ssh` and `.aws`. `grep` leaves these out when it searches a folder.

Subagents can't ask, so without auto-accept they can't do any of this. Approving is not a sandbox: a command or script you approve can read and send whatever you can.

### Code mode (opt-in)

`atom --code-mode`, or `"code_mode": true` in `config.json`, gives the model **one** tool — `python` — and every other tool becomes a method on `atom` inside it: `atom.read(path=...)`, `atom.grep(...)`, `atom.edit(...)`, `atom.bash(...)`, `atom.elevate(...)`, `atom.call('mcp__server__tool', ...)`, and `atom.tools()` / `atom.help(name)` to discover the rest. Why: one schema (~8 KB instead of ~16 KB), and one round trip for a whole batch of work — a script chains as many calls as it likes and `print`s only the answer, so file bodies and search dumps never enter the conversation. Intermediate values stay in Python between calls.

- **Parallel:** `atom.parallel({'a': ('read', {'path': 'src/main.rs'}), 'b': ('grep', {'pattern': 'fn x', 'path': 'src'})})` runs the calls at once on threads and returns `{key: output}`; a failing call reports its error and maps to `None`.
- **Approval:** a script that only reads (`atom.map`/`read`/`grep`/`glob`/`symbol`/`job`/`todo`/`memory` plus printing) runs without a prompt, and may read only what [needs no question](#what-asks-first); any other script, including one that uses variables from an earlier call, asks once, and that one yes covers every call inside it.
- **Cannot get stuck:** every script has a deadline (the driver interrupts it), nested calls are capped to what is left of that budget and time out on the socket, `python` can't be called from inside `python`, a blocked session errors after a bounded wait instead of waiting forever, and a panicking tool is reported as an error instead of leaving the call spinning. Without `python3` on PATH, atom ignores `--code-mode` with a warning and sends the individual tools.

Independent calls run in parallel; edits to the same file keep their order. When one response makes several calls, the transcript shows them as one row with progress, elapsed time and the first failure, in the order the model made them. A call that has to wait says why, such as "waiting for the edit to parser.rs", and later calls that touch something else start without waiting behind it. Identical searches in one response run once. A read-only call that hits a timeout, rate limit or dropped connection is retried twice before the model sees the error; commands and edits are never replayed. When a file changed on disk since the model read it, a failed `edit` shows the current lines where it lands so the model can send it again without another read.

When the model does a dedicated tool's job through bash or python (`cat`, `grep`, `find`, `sed -i`, a redirect into a file, a script that only wraps one tool call), the call still runs, and atom tells the model, not you, which tool to use next time. Commands with real shell work in them, such as a pipe into `wc` or a build, get no note. The system prompt has the full tool rules, and a short copy rides near the end of the conversation, where the model is working: it's added to your prompt (unless it was restated in the last ~1,500 tokens) and again after every ~10,000 tokens of new context in a long turn. It costs about 80 tokens each time, is hidden from the transcript, and doesn't disturb the prompt cache because it only goes into new messages.

## Reliability & Anti-Hallucination Guardrails

- **Verification history** survives compaction. F2 shows tracked file changes and the eight most recent recognized checks. Edits to recognized code files mark older checks stale. Atom records individual tool calls made through Python even when a script catches a failure.
- **Reading the badge** `✓ verified` means a recognized check passed after the latest tracked code edit. It cannot establish test coverage. Detection is heuristic and can miss custom runners, shell writes and external edits. Run checks directly, for example `!cargo test`. A successful output filter such as `tail` can hide the exit status of a piped test.
- **Automation** `atom -p "…" --json` includes `verified` (true, false, or null for neutral) and `evidence` with `modified_files`, `last_checks`, `active_error` and `edited_since_last_check`. Each check includes its command label, success flag `ok`, short summary and `stale` flag. Treat these fields as potentially sensitive command and output excerpts.
- **Claim-vs-Evidence Truth Gate:** a pre-stop gate catches unfinished todos, unverified code edits, and replies that claim tests or builds passed without an actual passing run observed after the latest edit.
- **Adaptive Effort Escalation:** automatically steps reasoning effort up when the agent hits repeated failures or stuck loops, then settles back once unstuck.
- **Loop stop:** ends the turn when 10 steps in a row have only failed and the model has made the same failing call at least 5 times, or when one failing call or one shell command has given the same output 12 times with no edit in between. Commands that wait (`sleep`, `watch`, `timeout`) or print nothing don't count unless they fail.
- **Pauses:** when a provider sends nothing for 10 seconds, the status line names the host and counts the seconds. A connection that died silently, as after sleep or a Wi-Fi change, is noticed within about 30 seconds on Linux, macOS and Android, and the turn goes on over a new one. The same happens when a provider stops sending even its keep-alives, after at least two minutes. Interrupting closes the connection, and a tool that hasn't stopped 3 seconds later is left behind so the turn can end.
- **Reactive Execution Rules:** background jobs and subagents push completion events directly to the model; anti-polling and anti-sleep bash rules prevent wasteful sleep-poll loops and accidental self-kill commands.

## Mods

[Guide, reference and examples](mods.md) · `atom mods --help` · `/mods`

Mods customize Atom: slash commands, tools, themes, hooks, keys, the header, footer and other parts of the interface, instructions, skills and default settings. Ask Atom to make one, or try a bundled one with `/mods browse`. Install a folder with `atom mods install PATH`, review it with `atom mods show NAME`, and activate it with `atom mods enable NAME`. Inside Atom, use `/mods help` for management commands and `/mods reload` to pick up changes made in your shell. Use `--no-mods` to start without them. Mods were called plugins up to 0.3.7, and the old names still work.

## Speech to text

**The quickest way to good dictation is to ask Atom:** *"set up dictation for me"*. It picks the right microphone, installs a local speech model that suits your hardware, and connects it. Nothing you say then leaves your computer.

The microphone at the right end of the input box, `ctrl+t` or `/voice` starts a recording of up to five minutes. A bar beside the microphone shows how loud you are. Stop with the same key, a click or Enter, and the words appear at the cursor. Nothing is sent to the model until you send it.

- **Recording** uses the system's default microphone, or the one set with `/settings stt_mic NAME` (part of its name is enough, such as `hyperx`), through `parecord`, `arecord`, `pw-record` or `ffmpeg` on Linux and FreeBSD, and `rec` (sox) or `ffmpeg` on macOS. Windows and Android aren't supported yet.
- **Transcribing** uses the first of these you have: the server in `stt_url`, a Groq or Mistral key, or your Google login (Gemini). The audio goes to that service. OpenAI and ChatGPT are never used on their own account; to use OpenAI anyway, set `stt_url`. Atom doesn't save it.
- **Context from the session** goes along with the audio, so names come out spelled right: the project and branch, names of files and symbols that came up, the end of the last exchange, and your draft up to the cursor. It's under 1,000 characters, without long numbers and keys. A server that doesn't take the context gets the audio alone. Turn it off with `/settings stt_context off`.
- **On your own machine**, run any server with OpenAI's `/audio/transcriptions`, or whisper.cpp's, and set its address: `/settings stt_url http://localhost:8000/v1` (for whisper.cpp `http://localhost:8080/inference`). `stt_model` picks another model.

## Skills

Skills are folders with a `SKILL.md`, in Claude Code's format. atom reads them from `.atom/skills` and `.claude/skills` in the project, its own `skills` folder in the config directory, and `~/.claude/skills`. The system prompt lists only each skill's name and description; the model loads a skill's text with the `skill` tool when the task calls for it, so an unused skill costs one line.

atom comes with its own: `atom-code`, `atom-frontend`, `atom-docs`, `atom-debug`, `atom-test`, `atom-review`, `atom-refactor`, `atom-security`, `atom-perf`, `atom-git`, `atom-api`, `atom-plan`, `atom-mods` (making mods), `atom-configure` (changing Atom's own settings) and `atom-dictation` (setting up speech to text). Models choose the one that fits the work by themselves. They're part of the program, so there's nothing to install. A skill of the same name in one of the folders above replaces atom's.

```sh
atom skills                     # installed and suggested skills
atom skills add --suggested     # taste-skill, impeccable, humanizer, ponytail, caveman
atom skills add owner/repo/path # any skill on GitHub (needs git; fetches only that folder)
atom skills search anti slop    # browse GitHub for skills
atom skills remove NAME
atom skills trust               # accept the skills this project brings
```

A project's own skills steer the model, so atom ignores them until you accept them: read them, then run `/skills trust` in atom or `atom skills trust` in the folder. When they change, for example after a `git pull`, atom asks again.

Installed skills are third-party instructions the model will follow: read one before you install it. `.source` in each folder records the repository and commit.

## Teams

The model can run persistent agents in parallel, each on any provider's model:

- `spawn` starts one in the background; its report arrives when it finishes a turn, waking the main model if it's idle.
- Agents `message` each other, the main model, or everyone.
- Anyone can `propose` an idea; the others `vote` with reasons and the main model gets the tally and `decide`s.
- The main model supervises: `watch` shows an agent's recent tool calls with ✓/✗ and the files it changed, `redirect` stops what it's doing and gives it a correction, and an agent that fails three calls in a row or runs 40 steps without reporting triggers an alert.
- The main model can `pause`, `resume` and `stop` agents.
- Every agent's conversation and the team's state are saved after each step. After a crash or restart, agents come back paused and resumable.

An agent's model runs on the provider that lists it; if that provider rejects the model, the agent falls back to the main model and says so.

## Clustering

Pair atom on two machines, on a LAN or Tailscale, and the model on one can use the other, whatever its OS:

```sh
# on the machine to be used
atom serve                      # listens on its Tailscale address, port 7477
atom serve --addr 192.168.1.20  # or on a LAN address
# it prints a one-time code; on the other machine
atom pair 100.101.102.103 k7mq2xhpw4nr
```

The model then has a `peer` tool: `run` runs any of its tools there (`bash`, `read`, `edit`, `python`, …), `ask` messages the model on that machine, which works there and replies (the conversation continues across asks), and `info` shows its OS, folder, shell and model. `run` and `ask` ask for approval unless auto-accept is on.

The [Atom app](app.md) pairs the same way and uses the same port: on a phone, run `atom serve` and enter the address and code in the app. `atom serve --local` is what the desktop app starts for this computer: it listens on 127.0.0.1 only, with a key it hands to the app.

A paired machine has full access to the serving one: commands, files and its model. Pair only machines you control. `atom serve --read-only` limits every paired machine to `read`, `grep`, `glob` and `map` in the folder it was started in (the app needs full access). `atom serve` lists the machines already paired, and `atom unpair NAME` removes one at once.

Pairing is an X25519 key exchange authenticated by the code (valid for 5 minutes and 5 tries), so neither the code nor the secret crosses the network. Every request is signed with the shared secret, expires after 60 seconds and is never accepted twice. Requests and answers are encrypted, so others on the network see only that two machines talk, when, how much and which kind of request. Both sides need atom 0.3.12 or newer. `atom serve` never listens on every interface by itself.

## Sessions

Sessions are saved per directory after every step (atomically, so a power loss keeps the last full step). `/resume` also lists Claude Code, Codex, OpenCode and InfiniteOC sessions for the directory: continue them in atom and the new turns are written back, so the original tool can continue too. `/search` searches past sessions in the current directory and `/export` saves a session as Markdown.

File-mutating turns record automatic checkpoints, so `/undo` (or `/rewind`) restores files on disk and rewinds the conversation (with `/checkpoints` listing every restore point). Compaction keeps the newest exchanges verbatim, summarizes the rest, and carries your own messages, unfinished todos and the list of touched files over word for word. The full transcript stays on disk (`transcript.md` in the session folder) and the summary points the model to it.

## Context and auto-compaction
Every chat request re-sends the whole conversation, so the context size *is* the bill. atom compacts automatically, and the point is derived rather than guessed:

- **The window is real.** It comes from what the provider reports for the model, the local server's loaded size, or the built-in table, and never shrinks below `context_window`. That window is the hard ceiling (88% of it, leaving room for the reply); a window learned from a real "too long" error wins over everything for the rest of the session.
- **The budget follows the price.** A compaction is not free: it costs a pass over the context, a summary, a new cache prefix and some files read again. So the budget is about 190k where cache reads cost a tenth of input, and 80k where every re-sent token is billed in full. It never passes 75% of the window, so a 200k model compacts near 150k with room left for a batch of reads. The point doesn't move with the hit rate of a single reply, and it stays at least 40k above what the last compaction left (window permitting). A bigger window doesn't buy a bigger budget. A window too small for this is its own limit.
- **Pruning only when it pays.** Slimming stale tool output needs no model call, but it rewrites the cached prefix. At the limit, atom prunes only if that frees a real stretch of room, and otherwise compacts straight away from the full context. Between compactions, `auto` leaves the prefix alone as long as the provider still serves it from cache. Once the cache has expired there is nothing to protect, so old output is slimmed before the next request.
- **Attachments have their own limit.** Every request carries all images and PDFs in the conversation again, and they are megabytes for few tokens. Images over 500 KB or 2000 px are sent as a smaller copy (your file isn't touched), PDFs can be up to 16 MB, and past 18 MB in total the oldest attachments give way to a note. If a server still answers that a request is too large, atom sends it again without attachments.
- **The handoff is dense, not lossy.** The summary is written as notes, not prose: one fact per line, every path, `path:line`, symbol, command, value and error string copied character for character, verified results marked as such, failed approaches kept so they aren't retried. The newest eighth of the budget stays verbatim (the current exchange and its tool results), and the rest is carried mechanically: the user's own messages, unfinished todos, verified state, files touched, and the full transcript on disk. `/cost`, the footer and the `[atom: …]` note show the point in force.

`/compact` forces it, `/prune` only prunes, and `settings` (`compact_at`) pins an explicit budget for one session.

## Configuration

`~/.config/atom/config.json`, written by `atom login`:

```json
{
  "auth": "openai",
  "base_url": "https://openrouter.ai/api/v1",
  "api_key": "$OPENROUTER_API_KEY",
  "model": "anthropic/claude-sonnet-4",
  "subagent_model": "deepseek/deepseek-chat",
  "providers": {
    "groq": {"auth": "openai", "base_url": "https://api.groq.com/openai/v1", "api_key": "$GROQ_API_KEY"},
    "claude": {"auth": "claude"}
  },
  "mcp_servers": {
    "docs": {"command": "npx", "args": ["-y", "some-mcp-server"]},
    "web": {"type": "http", "url": "https://example.com/mcp", "headers": {"Authorization": "Bearer ${TOKEN}"}}
  }
}
```

An `npx` server ignores packages installed in the project atom is opened in, and `python -m` ignores the project's modules, so a repository can't replace your server. To use a project's own copy, set `cwd` on the server.

| Key | Meaning |
|---|---|
| `auth` | `claude` (Claude Code login), `anthropic` (API key), `google` (Google/Antigravity subscription), `chatgpt` (ChatGPT subscription) or `openai` (any OpenAI-compatible API) |
| `base_url`, `api_key`, `model` | the endpoint; `api_key` may be `$ENV_VAR` |
| `providers` | more providers by name, each with `auth`, `base_url` and `api_key`; their models join `/model` |
| `subagent_model` | default model for subagents and agents |
| `model_tier` | `tiny`, `small` or `full`: how much prompt and how many tools the model gets; default by the size in its name ([Small models](#small-models)) |
| `effort`, `max_tokens`, `fast`, `show_thinking` | request options |
| `compact_at` | an explicit compaction budget in tokens (turns auto-compaction off); `0` or unset keeps it automatic |
| `context_window` | the model's real window, when the provider doesn't report one (a fact, not a budget: a bigger reported window wins) |
| `compact_cap` | optional ceiling on the derived budget (`0` = none) |
| `working_set` | optional hard ceiling on the context sent per request (`0` = off; the adaptive point normally makes this unnecessary) |
| `context_mode` | context diet mode: `auto` (default — cache-aware, prunes the turn the provider's cache goes cold or degrades, with automatic slimming on uncached providers), `slim` (always prune stale/old tool outputs), or `cache` (strict append-only) |
| `keepalive_min` | minutes to keep the prompt cache warm while idle (default 30, `0` = off). A ping every 4 minutes costs one cache read and saves writing the whole context again. Unless you set a value, only Anthropic's own API is pinged, and only from 20k tokens up |
| `threads`, `fallbacks`, `eager_tools` | Anthropic API features, on by default only for api.anthropic.com |
| `wire` | OpenAI wire protocol: `auto` (default), `responses`, or `completions` |
| `code_mode` | route tool calls through one `python` tool (`atom.*` API) instead of one schema per tool; default `false`: the model gets every tool directly *and* `atom.*` inside `python` for chains; `true` keeps only `python` |
| `lsp`, `sandbox`, `adaptive_effort` | enable/disable built-in LSP (`true`), OS sandbox for commands and `python` (`false`; needs bubblewrap on Linux, built in on macOS, not available on Windows; commands are refused while it is on but missing), and adaptive effort escalation (`true`) |
| `brave_api_key`, `google_cse_key` + `google_cse_cx`, `tavily_api_key`, `searx_url` | search tool engines, tried in that order (also `BRAVE_API_KEY`, `GOOGLE_CSE_KEY`/`GOOGLE_CSE_CX`, `TAVILY_API_KEY`, `SEARXNG_URL`); without them it falls back to DuckDuckGo, then to keyless Stack Exchange, Hacker News and Wikipedia |
| `stt_url`, `stt_key`, `stt_model` | your own [speech to text](#speech-to-text) server, its key (may be `$ENV_VAR`) and the model |
| `stt_mic` | the microphone to dictate with, by a part of its name; default the system's |
| `stt_context` | `false` sends only the audio to be transcribed, nothing about the session |
| `scratch_dir` | folder for scratchpads and other working files, an absolute path or `~/…`; default `scratch` in atom's data directory (`~/.local/share/atom/scratch` on Linux) |
| `auto_accept`, `mods` | start with auto-accept on, like `--yolo` (`false`); load installed [mods](mods.md) (`true`) |
| `output_cap`, `read_lines`, `reminder_every` | characters of tool output the model sees (`20000`), lines a read returns (`2000`), tool rounds between reminders of the request (`20`, `0` = off) |
| `theme`, `reduced_motion`, `expand_thinking`, `expand_tools` | theme from a mod, still marks instead of animations, and whether thinking and tool output start expanded (all off by default) |
| `discord` | `true` shows on your Discord profile that you use Atom, while a terminal session is open and the Discord desktop app runs on the same computer: the model, whether it is working, tokens, context use, how long Atom has been open, and a **Get Atom** button. Folders, prompts and costs are never sent. Default `false`; `/settings discord on` applies at once |
| `mcp_servers` | MCP servers, in Claude Code's `mcpServers` format |
| `peers` | paired machines, written by `atom pair` and `atom serve` (holds secrets; the file is private) |

Project instructions come from `AGENTS.md` (or `CLAUDE.md`) in each directory from the repository root down to the working directory.

## Design

- Atom uses synchronous Rust networking and a terminal event loop. The welcome atom keeps moving at about 30 frames a second while that screen is open; reduced motion holds it still.
- **Fast:** tool calls start while the model is still streaming, independent calls run in parallel, and connections are reused.
- **Cheap:** slim mode is on by default — zero-LLM-call micro-pruning continuously strips superseded file reads, old bulky tool outputs, and completed-turn reasoning while keeping full discovered context window headroom (up to 400k), with `/prune`, `/slim [auto|on|off]`, 2-breakpoint prompt caching (including Anthropic over OpenRouter), and live token/cost/saved-tokens tracking (`/cost` and the header gauge). On Anthropic's API, message threads send only new turns. Repeated reads, searches and unchanged command output come back as short notices.

## Development

From this checkout, install the full build with `cargo install --locked --path .`. For a smaller build without raster image decoding, use `cargo install --locked --path . --no-default-features`. Markdown, web text, tool output and session views work in both. The v0.1.0 release predates these features.

```sh
cargo test --release
```

Tests use local mock providers and temporary directories; some integration tests may discover tools installed on your machine.

The code is in `src/`:

| File | |
|---|---|
| `main.rs` | command line |
| `tui.rs` | Graphite terminal interface, 3D ASCII atom, diff cards and local panels in `tui/panel.rs` |
| `agent.rs` | conversations, tool loop, verification ledger & truth gate, subagents, compaction, sessions |
| `api.rs` | Anthropic, OpenAI `/v1/responses` and Chat Completions streaming, model discovery |
| `tools.rs` | built-in tools (`read`, `symbol`, `memory`, `edit`, `bash`, sandboxing, checkpoints) |
| `lsp.rs` | zero-dependency LSP client, post-edit diagnostics and IDE queries |
| `repomap.rs` | multi-language symbol graph, PageRank repo-map, surgical spans and caller lookup |
| `team.rs` | agent teams, messages, votes |
| `mcp.rs` | MCP client |
| `cluster.rs` | pairing machines, the `peer` tool |
| `app.rs` | the Atom app's `/app` protocol and session workers (the app itself is in `apps/atom-app`) |
| `mods.rs` | mod management and session registry, with the manifest in `mods/manifest.rs` and hooks in `mods/hooks.rs` |
| `providers.rs` | provider discovery |
| `config.rs` | config and login |
| `interop.rs` | Claude Code, Codex and OpenCode sessions |
| `net.rs`, `media.rs` | fetch and search, images and PDFs |
| `speech.rs` | recording and speech to text |

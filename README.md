# atom

A tiny, fast terminal coding agent. One 3.5 MB static binary, starts in about half a millisecond, and talks to any model: Claude, OpenAI-compatible APIs, or local servers.

```
◆ atom  anthropic/claude-fable-5  ~/code/app          ctx 41k/256k · cache 96%
> fix the flaky parser test and run the suite
● grep(fn parse_header src)
● read(src/parser.rs)
● edit(src/parser.rs)
● bash(cargo test)
Fixed: the header parser assumed a trailing newline (src/parser.rs:88). 214 tests pass.
```

## Install

```sh
cargo build --release
install -m755 target/release/atom ~/.local/bin/atom
atom login        # pick a provider
atom              # start
```

Runs on Linux, macOS and Windows; CI builds and tests all three and keeps the binaries as artifacts. Needs a Rust toolchain with edition 2024. Optional: `rg` (ripgrep) for faster search (atom has a built-in fallback), Python 3 for the python tool, `sqlite3` for OpenCode sessions.

| | Linux | macOS | Windows |
|---|---|---|---|
| Commands run in | bash | bash | Git Bash if installed, else PowerShell |
| `sudo` in commands | pkexec password window | macOS password dialog | – |
| Spotting input prompts | exact (via `/proc`) | from the output | from the output |
| Config | `~/.config/atom` | `~/.config/atom` | `%APPDATA%\atom` |
| Claude Code login | `~/.claude` | Keychain | `~/.claude` |

## Providers

`atom login` shows your current setup and lists what it finds on the machine. It checks the choice by listing its models, then makes it the default or adds it next to your current one, keeping the rest of your config. Choices:

- **Claude Code login** (your subscription). Note that using it outside Claude Code may break Anthropic's terms.
- **API keys** in the environment: Anthropic, OpenAI, OpenRouter, Groq, DeepSeek, Mistral, Gemini, xAI, Together, Fireworks, Cerebras, Moonshot, Z.ai, DashScope, NVIDIA, Hugging Face.
- **Providers configured in OpenCode** and Codex's API key.
- **Local servers**: Ollama, LM Studio, llama.cpp, vLLM.
- **Any OpenAI-compatible endpoint** by URL.

All providers' models are in one `/model` list: pick a name and atom switches to the provider that has it (`provider:model`, for example `ollama:qwen3:8b`, picks one explicitly). Context windows are discovered per model (local servers report what they actually loaded), and atom compacts at 80% of the window or 256k tokens, whichever is smaller.

## Using it

| Key | |
|---|---|
| `enter` | send; while busy, queue (queued messages go together as one) |
| `ctrl+enter` | send everything queued now: a running command moves to the background, a generating model is interrupted |
| `esc` | interrupt |
| `ctrl+b` | move a running command to the background |
| `shift+tab` | toggle auto-accept for tool calls |
| `ctrl+o` | expand reasoning |
| `ctrl+v` | paste a clipboard image |
| `!cmd` | run a shell command yourself; its output joins the next turn |

Commands: `/model`, `/effort`, `/fast`, `/compact`, `/clear`, `/resume`, `/fork`, `/agents`, `/providers`, `/mcp`, `/login`, `/help`.

From the shell: `atom -c` continues the last session here, `atom -r` picks one, `atom -p "prompt"` runs once and prints, `atom models` and `atom mcp` list what's available.

## Tools

The model gets dedicated tools, so it rarely needs the shell for files:

- **Files and search:** `read` (files, directories; long files end with an outline of their definitions so the model reads only the ranges it needs), `grep`, `glob`, `edit` (several replacements at once), `write`, `patch` (multi-file diffs), `files` (move, copy, delete).
- **Running things:** `bash` runs detached, with no terminal. When a command stops for input, atom shows you the prompt and you answer or decline; `sudo` asks through pkexec. Long commands move to the background and report when they finish. `python` is a persistent session like a notebook: variables persist and plots come back as images.
- **Web:** `fetch`, `search`.
- **Planning and people:** `todo`, `ask` (the model asks you a question).
- **Self-tuning:** `settings` lets the model change its own session: effort, model, compaction point, how much tool output it sees, read size, subagent model, reminder interval. `make_tool` turns a repeated command sequence into a project tool (`my_<name>`); parameters arrive as quoted shell variables, tools are stored in atom's data folder rather than the repo, and running one asks for approval like `bash`.
- **Delegation:** `task` runs a subagent, optionally as a fork that shares your context and prompt cache, or in the background. `agent` runs a team (below).
- **MCP:** servers from your config, over stdio or streamable HTTP. Big servers sit behind one `mcp` tool so their schemas don't ride along in every request.

Independent calls run in parallel; edits to the same file keep their order.

## Teams

The model can run persistent agents in parallel, each on any provider's model:

- `spawn` starts one in the background; its report arrives when it finishes a turn, waking the main model if it's idle.
- Agents `message` each other, the main model, or everyone.
- Anyone can `propose` an idea; the others `vote` with reasons and the main model gets the tally and `decide`s.
- The main model supervises: `watch` shows an agent's recent tool calls with ✓/✗ and the files it changed, `redirect` stops what it's doing and gives it a correction, and an agent that fails three calls in a row or runs 40 steps without reporting triggers an alert.
- The main model can `pause`, `resume` and `stop` agents.
- Every agent's conversation and the team's state are saved after each step. After a crash or restart, agents come back paused and resumable.

An agent's model runs on the provider that lists it; if that provider rejects the model, the agent falls back to the main model and says so.

## Sessions

Sessions are saved per directory after every step (atomically, so a power loss keeps the last full step). `/resume` also lists Claude Code, Codex, OpenCode and InfiniteOC sessions for the directory: continue them in atom and the new turns are written back, so the original tool can continue too.

Compaction keeps the newest exchanges verbatim, summarizes the rest, and carries your own messages and the list of touched files over word for word. The full transcript stays on disk (`transcript.md` in the session folder) and the summary points the model to it.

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

| Key | Meaning |
|---|---|
| `auth` | `claude` (Claude Code login), `anthropic` (API key) or `openai` (any OpenAI-compatible API) |
| `base_url`, `api_key`, `model` | the endpoint; `api_key` may be `$ENV_VAR` |
| `providers` | more providers by name, each with `auth`, `base_url` and `api_key`; their models join `/model` |
| `subagent_model` | default model for subagents and agents |
| `effort`, `max_tokens`, `fast`, `show_thinking` | request options |
| `compact_at` or `context_window` | override the discovered context size |
| `keepalive_min` | keep the prompt cache warm while idle (off by default: each ping resends the context) |
| `threads`, `fallbacks`, `eager_tools` | Anthropic API features, on by default only for api.anthropic.com |
| `brave_api_key` | Brave Search for the search tool (DuckDuckGo otherwise) |
| `mcp_servers` | MCP servers, in Claude Code's `mcpServers` format |

Project instructions come from `AGENTS.md` (or `CLAUDE.md`) in each directory from the repository root down to the working directory.

## Design

- **Light:** four crate dependencies (crossterm, serde_json, ureq, unicode-width), no async runtime. The binary is 3.5 MB and idles with no CPU.
- **Fast:** tool calls start while the model is still streaming, independent calls run in parallel, and connections are reused.
- **Cheap:** the history is append-only, so the prompt cache keeps hitting. On Anthropic's API, message threads send only new turns. Repeated reads, searches and unchanged command output come back as short notices.

## Development

```sh
cargo test --release
```

Tests use local mock providers and temporary directories; they never touch your real sessions or config.

The code is in `src/`:

| File | |
|---|---|
| `main.rs` | command line |
| `tui.rs` | the full-screen interface |
| `agent.rs` | conversations, the tool loop, subagents, compaction, sessions |
| `api.rs` | Anthropic and OpenAI-compatible streaming, model discovery |
| `tools.rs` | built-in tools |
| `team.rs` | agent teams, messages, votes |
| `mcp.rs` | MCP client |
| `providers.rs` | provider discovery |
| `config.rs` | config and login |
| `interop.rs` | Claude Code, Codex and OpenCode sessions |
| `net.rs`, `media.rs` | fetch and search, images and PDFs |

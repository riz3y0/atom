![atom — A coding agent for your terminal](docs/atom.svg)

<p align="center">
  <a href="#install">Install</a> &nbsp; / &nbsp;
  <a href="#one-bug-two-branches">Walkthrough</a> &nbsp; / &nbsp;
  <a href="docs/manual.md">Manual</a> &nbsp; / &nbsp;
  <a href="https://github.com/riz3y0/atom/releases">Releases</a> &nbsp; / &nbsp;
  <a href="https://github.com/riz3y0/atom/actions/workflows/ci.yml">Builds</a>
</p>

**Pick a model. Give it a working directory. Keep your hands on the keyboard.**

Atom is a terminal coding agent written in Rust. It can trace a symbol across a repository, edit its callers, and run the tests. Press **F2** to see which files it touched and what actually passed. Edit the code again and the earlier result goes stale.

```text
 ✦ atom   ~/src/orbit (main)                         ✓ verified
 ──────────────────────────────────────────────────────────────
 ❯ Fix the parser for files without a final newline.

 ✓ ⌘ Symbol  references → parse_header
 ✓ ◈ Read    src/parser.rs
 ✓ ✎ Edit    src/parser.rs                             +2 −1
 ✓ ❯ Bash    cargo test parser

   The parser now accepts a final line without a newline.
   All 12 parser tests passed. I didn't run the full suite.
```

*Example session, condensed.* [How verification works](docs/manual.md#reliability--anti-hallucination-guardrails)

## Install

**Linux x86-64** or **macOS on Apple silicon**

```sh
curl -fsSL https://raw.githubusercontent.com/riz3y0/atom/v0.1.0/install.sh | sh
```

**Windows x64** · PowerShell

```powershell
irm https://raw.githubusercontent.com/riz3y0/atom/v0.1.0/install.ps1 | iex
```

The [shell](install.sh) and [PowerShell](install.ps1) installers check the download against the release’s SHA-256 manifest and run `atom --version` before replacing the executable. They use `.local/bin` under your home directory. Add that directory to your PATH if needed, or set `ATOM_INSTALL_DIR` to an absolute path before installing.

<details>
<summary>Manual download or build from source</summary>

Download the binary for your platform and `SHA256SUMS` from [v0.1.0](https://github.com/riz3y0/atom/releases/tag/v0.1.0). Verify its hash, rename it to `atom` or `atom.exe`, and put it on your PATH. On Unix, run `chmod +x atom`.

To compile locally with a Rust toolchain supporting edition 2024, run

```sh
git clone https://github.com/riz3y0/atom.git
cd atom
cargo install --locked --path .
```

</details>

## First run

```sh
atom login
atom
```

Run these from a project you trust. Choose a [provider](docs/manual.md#providers) or point Atom at a local server such as Ollama. Switch models with `/model`. For a first prompt, try **“Trace how this project starts. Show me the entry point and the first test you’d run.”**

> [!IMPORTANT]
> Atom can change files and run commands with your permissions. Review approvals before accepting. Keep auto-accept off while exploring. The optional `--sandbox` limits shell commands on supported systems. It does not isolate every tool.

## One bug, two branches

Suppose a parser test fails only on the last line of a file. You have two plausible fixes and want to try both.

| In Atom | What happens |
| --- | --- |
| `/map parser` | Find the definitions worth reading. |
| `!cargo test parser` | Run the failing case yourself. Atom sees the output on the next turn. |
| `/fork` | Save a separate conversation for the experiment. Both sessions share the working directory. |
| `Try fixing the reader in @src/parser.rs` | Follow the diff as Atom edits. Press **Alt+E** to expand it. |
| **F2** | Inspect the command, outcome, and touched files. |
| `/checkpoints` → `/undo` | Restore checkpointed edits before trying the other approach. Shell side effects stay on disk. |

Close the terminal and pick up here with `atom -c`. Use `atom -r` to choose between saved conversations.

## While it works

| Key | Action |
| --- | --- |
| **Enter** | Queue a follow-up while Atom is busy. |
| **Alt+S** | Send the queued messages now. |
| **Ctrl+B** | Move a running command into the background. |
| **Ctrl+R** | Search previous prompts and bring one back for editing. |
| **Esc** | Interrupt the current turn or close a panel. |

Prefer a quieter terminal? Set `ATOM_REDUCED_MOTION=1`. For scripts, `atom -p "Summarize the changes" --json` returns the response, session ID, usage, and verification evidence. Command excerpts can contain sensitive data.

## Under the hood

Atom starts independent reads while the model is still streaming. Conflicting writes wait. When context gets tight, it can drop superseded tool output locally and carry the verification history into a shorter conversation.

[Tool reference](docs/manual.md#tools) · [Python code mode](docs/manual.md#code-mode-opt-in) · [Sessions](docs/manual.md#sessions) · [Context management](docs/manual.md#context-and-auto-compaction) · [Configuration](docs/manual.md#configuration) · [Source tour](docs/manual.md#development)

![atom — A coding agent for your terminal](docs/atom.svg)

<p align="center">
  <a href="#install">Install</a> &nbsp; / &nbsp;
  <a href="#demos">Demos</a> &nbsp; / &nbsp;
  <a href="docs/manual.md">Manual</a> &nbsp; / &nbsp;
  <a href="https://github.com/riz3y0/atom/releases">Releases</a> &nbsp; / &nbsp;
  <a href="https://github.com/riz3y0/atom/actions/workflows/ci.yml">Builds</a>
</p>

Atom is a terminal coding agent written in Rust. Trace a symbol across a repository, edit its callers, and run tests in one session. Press **F2** to inspect what changed and which checks passed.

## Install

**Linux x86-64** or **macOS on Apple silicon**

```sh
repo=https://raw.githubusercontent.com/riz3y0/atom
curl -fsSL "$repo/v0.1.0/install.sh" | sh
```

**Windows x64** · PowerShell

```powershell
$repo = "https://raw.githubusercontent.com/riz3y0/atom"
irm "$repo/v0.1.0/install.ps1" | iex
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

## Demos

### From a failing case to a passing check

A slug generator turns three spaces between words into three hyphens, producing `night---sky`. Watch Atom find the file, change the whitespace handling, and run two tests. Press **F2** to see which command passed and which file changed.

<details>
<summary>▶ Play the edit and verification demo · 14 seconds</summary>

![Atom completes a file path, edits slug.py, runs two unit tests and opens the F2 session view](docs/run.gif)

</details>

### Bring a prompt back without running it

Press **Ctrl+R**, type a word you remember, and press **Enter** to put the matching prompt back in the editor. Type `/` to browse commands or narrow the list to `/map`.

<details>
<summary>▶ Play the keyboard demo · 9 seconds</summary>

![Atom searches prompt history for spaces, restores the matching draft and filters slash commands](docs/keys.gif)

</details>

Both recordings use the Atom terminal interface in a temporary project. A scripted local provider supplied the model responses. Atom performed the file edit and ran the tests with auto-accept enabled for the demo.

## While it works

| Key | Action |
| --- | --- |
| **Enter** | Queue a follow-up while Atom is busy. |
| **Alt+S** | Send the queued messages now. |
| **Ctrl+B** | Move a running command into the background. |
| **Ctrl+R** | Search previous prompts and bring one back for editing. |
| **Esc** | Interrupt the current turn or close a panel. |

Prefer a quieter terminal? Set `ATOM_REDUCED_MOTION=1`. For scripts, `atom -p "Summarize the changes" --json` returns the response, session ID, usage, and verification evidence. Command excerpts can contain sensitive data.

## Leave a trail

Use `/fork` to try a different approach in a separate conversation. Both sessions share the working directory. Check `/checkpoints` before using `/undo` to restore files. Shell side effects stay on disk.

Resume the last conversation with `atom -c`, or choose a saved session with `atom -r`.

## Under the hood

Atom starts independent reads while the model is still streaming. Conflicting writes wait. When context gets tight, it can drop superseded tool output locally and carry the verification history into a shorter conversation.

[Tool reference](docs/manual.md#tools) · [Python code mode](docs/manual.md#code-mode-opt-in) · [Sessions](docs/manual.md#sessions) · [Context management](docs/manual.md#context-and-auto-compaction) · [Configuration](docs/manual.md#configuration) · [Source tour](docs/manual.md#development)

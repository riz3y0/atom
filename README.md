![atom — A coding agent for your terminal](docs/atom.svg)

Atom helps you understand a codebase, make changes, and run tests from your terminal.

## Install

**Linux x64 · macOS Apple silicon**

```sh
curl -fsSL https://raw.githubusercontent.com/riz3y0/atom/v0.1.0/install.sh | sh
```

**Windows x64 · PowerShell**

```powershell
irm https://raw.githubusercontent.com/riz3y0/atom/v0.1.0/install.ps1 | iex
```

Both installers put Atom in `~/.local/bin`. If your terminal can’t find `atom`, add that folder to your PATH.

## Models

Use GPT, Claude, Gemini, DeepSeek, or a local model through Ollama or LM Studio. Run `atom models` to see what’s available on your machine. Type `/model` inside Atom to switch.

## Try it

1. Run `atom login` and choose a [model provider](docs/manual.md#providers).
2. Open a project folder and run `atom`.
3. Ask **“Where does this app start? Walk me through the first request.”**

Review file changes and commands before approving them. Press **F2** to see what changed and which tests passed. Come back later with `atom -c`.

<details>
<summary>▶ Watch Atom fix a bug and run two tests · 14 seconds</summary>

![Atom edits a slug generator, runs the tests and shows the results](docs/run.gif)

A scripted local model guided this demo. Atom made the edit and ran the tests with auto-approval enabled.

</details>

[Keyboard demo](docs/keys.gif) · [Manual](docs/manual.md) · [Downloads](https://github.com/riz3y0/atom/releases)

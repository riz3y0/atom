![atom — A coding agent for your terminal](docs/atom.svg)

Atom helps you understand a codebase, make changes, and run tests from your terminal.

## Install

**Linux · macOS · FreeBSD · Android (Termux)**

```sh
curl -fsSL https://raw.githubusercontent.com/riz3y0/atom/v0.3.8/install.sh | sh
```

**Windows x64 · ARM64 · PowerShell**

```powershell
irm https://raw.githubusercontent.com/riz3y0/atom/v0.3.8/install.ps1 | iex
```

Both installers put Atom in `~/.local/bin` (in Termux, `$PREFIX/bin`). If your terminal can’t find `atom`, add that folder to your PATH.

Prebuilt for Linux x64, ARM64, ARMv7 and RISC-V (static, any distro), macOS Apple silicon and Intel, Windows x64 and ARM64, FreeBSD x64, and Android ARM64 in Termux. Elsewhere, build from source with `cargo install --locked --path .`.

## Atom app

Run and follow Atom sessions from a window on your desktop, or from your phone while Atom works on your computer. The app is for Linux, macOS, Windows, Android and iOS, written in Rust. Desktop downloads include the `atom` command. On a phone, run `atom serve` on the computer and pair with the code it prints. See the [app guide](docs/app.md).

<p><img src="docs/img/desktop-approve.png" height="300" alt="Atom app on Linux"> <img src="docs/img/android-chat.png" height="300" alt="Atom app on Android"> <img src="docs/img/ios-home.png" height="300" alt="Atom app on iPhone"></p>

## Models

Use GPT, Claude, Gemini, DeepSeek, or a local model through Ollama or LM Studio. Run `atom models` to see what’s available on your machine. Type `/model` inside Atom to switch, or `/lottery` to let a slot machine pick. Small local models get a shorter prompt and fewer tools, and Atom repairs their slightly broken tool calls.

Atom comes with expert guides for code, frontend, docs, debugging, tests, reviews and more, which the model loads when the work calls for one. [Add your own](docs/manual.md#skills).

## Mods

Make Atom yours with [mods](docs/mods.md): themes, slash commands, keys, tools, hooks, a live status line and more, in one JSON file. Try `/mods browse`, or ask Atom to write one for you.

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

[Keyboard demo](docs/keys.gif) · [Manual](docs/manual.md) · [App](docs/app.md) · [Downloads](https://github.com/riz3y0/atom/releases)

# Mods

[Back to Atom](../README.md) · [Manual](manual.md) · [Starter](../examples/hello/atom-mod.json) · [Full theme](../examples/aurora/atom-mod.json) · [Status and keys](../examples/gitline/atom-mod.json) · [Blocking hook](../examples/guard/atom-mod.json)

A mod changes how Atom looks, talks and works. It is one JSON file, and it can hold any of these:

| Section | What it adds |
| --- | --- |
| [`commands`](#commands) | slash commands that draft or send a prompt, run a shell command, or run other slash commands |
| [`tools`](#tools) | shell tools the model can call |
| [`theme`, `themes`](#themes) | 18 colours, in as many versions as you like |
| [`hooks`](#hooks) | notifications and shell commands at seven points of a session, which can stop a tool or tell the model something |
| [`keys`](#keys) | your own keys for commands, shell commands and text |
| [`ui`](#interface) | name, mark, spinner, prompt sign, placeholder, header, footer and a live status |
| [`instructions`](#instructions-and-skills) | rules added to every session's system prompt |
| [`skills`](#instructions-and-skills) | guides the model loads when it needs them |
| [`settings`](#settings) | your defaults for Atom's settings |

The quickest way to get one is to ask Atom: *“make a mod that shows the time in the header and runs my tests on F6”*. It comes with a skill for that, `atom-mods`, and one for its settings, `atom-configure`.

Mods were called plugins up to 0.3.7. Installed plugins move over by themselves, and `atom-plugin.json`, `/plugins`, `atom plugins`, `--no-plugins` and the `plugins` setting still work. Going back to an older Atom needs the `mods` folder in the config directory renamed to `plugins`.

## Try one

```text
/mods browse
/mods install @aurora
/mods show aurora
/mods enable aurora
```

F7 and F8 now switch between its two themes. `/mods disable aurora` takes it away again.

## Make one

In Atom's chat input:

```text
/mods init studio
/mods install studio
/mods show studio
/mods enable studio
/studio:explain main
```

Or in your shell, without a model login:

```sh
atom mods init studio
atom mods validate studio
atom mods install studio
atom mods enable studio
```

Atom reads its own copy, not your folder. After you edit `studio/atom-mod.json`, run `update studio` and `enable studio` again. Inside Atom changes apply at once, except `instructions` (from the next session) and `settings` (from the next start). Changes made in a shell reach an open session with `/mods reload`. Wait for active work to finish first.

## The file

```json
{
  "api": 1,
  "name": "history",
  "version": "1.0.0",
  "description": "Trace the history of a file",
  "commands": {
    "trace": {
      "description": "Explain the last change to a file",
      "prompt": "Use mod__history__last to find the last commit touching {{args}}. Explain what changed."
    }
  },
  "tools": {
    "last": {
      "description": "Find the latest Git commit touching a workspace path",
      "command": "git --no-pager log -1 --oneline -- \"$P_PATH\"",
      "params": { "path": "File relative to the workspace" },
      "timeout": 15
    }
  }
}
```

`api`, `name`, `version` and `description` are required, and at least one section. Names start with a lowercase letter and have up to 24 lowercase letters, digits and single underscores. A section holds up to 32 entries and the file up to 128 KiB. Prompts, shell commands, instructions and skill texts can be a string or an array of lines. Unknown fields are errors.

Shell commands run in the workspace with bash, or PowerShell on Windows without Git Bash. Any programs they use must be installed already.

### Commands

A command is typed as `/history:trace`, or `/trace` when no other command has that name. It has a `description` and one of these:

- **`prompt`** goes to the input for you to review. With `"send": true` it is sent at once. `{{args}}` stands for the text after the command; without it, that text is added as a paragraph. A prompt starts with ordinary text.
- **`run`** is a shell command that *you* run, like `!command`: there's no approval prompt, and its output joins the conversation. The text after the command is in `$P_ARGS`.
- **`do`** is a list of 1–8 slash commands, such as `["/theme history", "/effort high"]`. It can't run another such list.

### Tools

The model sees a tool as `mod__history__last`. Each parameter is a required string, in `$P_PATH` for `path` (`$env:P_PATH` in PowerShell). Keep them quoted, and don't evaluate input as code. `timeout` is 1–600 seconds, 120 by default.

Approvals show the script with its values. Tools follow Atom's sandbox, cancellation and auto-accept settings. In code mode they stay direct tools with their own previews, and calls through the Python bridge are refused.

### Themes

`theme` is selected with `/theme history`. Each entry of `themes` is another one, `/theme history:name`. `/theme default` goes back, and `/settings theme history` keeps a choice. A mod can also select its own with `"settings": {"theme": "history"}`.

Colours are written `#RRGGBB`. Leave out what should stay as it is.

| Colour | Where |
| --- | --- |
| `glow` | the light of the interface. It normally follows the model, and tints accents, selections and panels |
| `accent` | marks, the prompt sign and highlights, if they should differ from `glow` |
| `text`, `muted`, `faint` | main text, secondary text, hints and lines |
| `cyan`, `blue`, `deep`, `pink` | paths and branches, secondary accents |
| `red`, `green`, `yellow` | errors, success, warnings |
| `diff_add`, `diff_del`, `diff_hunk` | backgrounds of diff lines |
| `panel`, `select`, `card` | backgrounds of panels, the selected row and card headers |

Atom doesn't paint the terminal's own background, so choose colours that can be read on yours.

### Hooks

| Event | When |
| --- | --- |
| `session_start` | Atom opens, or a session is cleared or resumed |
| `turn_start`, `turn_end` | you send a prompt; the model is done |
| `tool_start`, `tool_end` | around each tool call |
| `ask` | an approval is waiting |
| `error` | something failed |

A hook is a line of text to show, an object, or a list of both:

```json
{
  "hooks": {
    "turn_end": "Turn complete",
    "ask": { "run": "notify-send 'Atom needs you'" },
    "tool_start": { "tools": ["bash"], "run": "./allowed.sh \"$ATOM_COMMAND\"", "block": true },
    "tool_end": { "tools": ["edit", "write"], "run": "./lint.sh \"$ATOM_PATH\"", "feedback": true, "timeout": 30 }
  }
}
```

- `toast` shows a line of up to 120 characters.
- `run` is a shell command. `show` displays the first line it prints. `timeout` is 1–600 seconds, 10 by default.
- `tools` limits a tool hook to these tools. A name can end in `*`, such as `mcp__*`.
- `block` is for `tool_start`: unless the command exits with 0, the tool doesn't run and the model reads what the command printed. A command that can't start or takes too long blocks too.
- `feedback` is for `tool_end`: the model reads what the command printed after the tool's own output.

Commands get `$ATOM_EVENT`, `$ATOM_MOD`, `$ATOM_TOOL`, `$ATOM_PATH`, `$ATOM_COMMAND`, `$ATOM_OK` and `$ATOM_MESSAGE` (your prompt, the reply, the question or the error, up to 4,000 characters). The whole event is on standard input as JSON, with the tool's `input` and `output`.

Tool hooks also run in print mode, in the app and for subagents, and the tool waits for them. Tools that start agents or change the session itself (`task`, `agent`, `settings`, `present`) don't have them. The other events belong to the terminal interface and run in the background. A blocking hook is a guard rail, not a sandbox: a script can do the same thing another way.

### Keys

```json
{ "keys": { "f6": "/history:trace src/main.rs", "alt+t": "!cargo test", "alt+i": "Explain this to a newcomer: " } }
```

A key is `ctrl+` or `alt+` with a character (letters also with `shift+`), or `f1` to `f12`. It runs a slash command, runs a shell command that starts with `!`, or inserts text. These keys win over Atom's own, except `ctrl+c`, `ctrl+d` and the ones terminals can't tell from others (`ctrl+h`, `i`, `j`, `m`, `[`). Your terminal may keep some for itself.

### Interface

```json
{
  "ui": {
    "brand": "history", "mark": "◆", "prompt": "›", "spinner": ["◐", "◓", "◑", "◒"],
    "placeholder": "what happened here?", "thinking": "Digging",
    "status": { "run": "date +%H:%M", "every": 30 },
    "header": "{status}", "footer": "{model} · {context} · {cost}"
  }
}
```

- `brand` (up to 16 characters) and `mark` are at the top left. `prompt` is the sign in front of what you type. `mark`, `prompt` and each of up to 60 `spinner` frames are one column wide.
- `placeholder` is shown in the empty input and `thinking` while the model works.
- `status` runs a command every 2–3600 seconds (30 by default) and keeps the first line it prints.
- `header` is added at the top right, if there's room, and `footer` replaces the key hints. Both can contain `{model}`, `{effort}`, `{cwd}`, `{branch}`, `{context}`, `{cache}`, `{cost}`, `{session}` and `{status}`. A status that neither mentions goes to the header.

When several mods set the same thing, the last one by name wins. Headers, hooks and instructions add up.

### Instructions and skills

`instructions` is text for the system prompt of every session, up to 24 KiB. It costs tokens each time, so keep it short and put longer guides in a skill:

```json
{ "skills": { "release": { "description": "How we cut a release", "text": ["# Releasing", "1. Bump the version."] } } }
```

The model sees the name, here `history-release`, and the description, and loads the text when it needs it. Up to 84 characters of the description are shown to it.

### Settings

`"settings": {"effort": "high", "reduced_motion": true}` changes defaults. What you saved with `/settings`, flags and environment variables all win over a mod. Mods can't set keys and other secrets, or `auto_accept`, `sandbox`, `mods`, `scratch_dir`, `searx_url` and `stt_url`. `/settings` shows your saved values, not those from mods; `/mods` lists which settings a mod brings.

## Trust and updates

Mods are yours, not a project's. Atom keeps installed copies in the `mods` folder of its [config directory](manual.md#configuration). Opening a repository that contains a mod doesn't install it, and nothing in a mod runs before you enable it.

An enabled mod can run commands with your permissions, outside the sandbox for hooks and the status, and without asking. `/mods show NAME` prints all of it: read it first. Its instructions and descriptions go to the model. Keep secrets out of the file. What shell commands change isn't covered by `/undo`.

| Command | Effect |
| --- | --- |
| `atom mods list` | what is installed, on or off, with everything each mod adds |
| `atom mods browse [QUERY]` | search the mods that come with Atom, installed as `@name` |
| `atom mods install github:OWNER/REPO/PATH@REF` | install from a public GitHub repository. Leave out the path for a file at the root, and the ref for HEAD. A commit hash pins the download |
| `atom mods update studio` | validate the edited file and replace the installed copy, which is then off |
| `atom mods disable studio` | keep it, but don't load it |
| `atom mods remove studio` | delete the installed copy. Your folder stays |
| `atom --no-mods` | start once without mods. Skills, MCP servers and project tools still load |

Other open sessions keep what they loaded until `/mods reload` or a restart.

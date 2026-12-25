---
name: atom-mods
description: Make and manage atom mods: commands, tools, themes, hooks, keys, UI, skills.
---

# Making an atom mod

A mod is one JSON file, `atom-mod.json`. It can change atom's looks, words, keys, commands, tools and behaviour. Use only the fields below: unknown ones are errors.

## Steps

1. Pick the smallest set of sections that does what was asked. A single setting isn't a mod: load `atom-configure`.
2. Write `NAME/atom-mod.json` where the user keeps such things, or in the working directory. `atom mods init NAME` makes a starter.
3. Run `atom mods validate NAME` and fix what it reports. Try every shell command by itself.
4. Run `atom mods install NAME` (`update NAME` if it's installed already). The copy is off.
5. Tell the user what it runs and when, then to type `/mods enable NAME` in atom. Enabling means trusting it, so do it for them (`atom mods enable NAME`) only if they asked. An open session then needs `/mods reload`.

Atom reads its installed copy, not your folder: after an edit, `update` and enable again. Problems show up in `/mods`. `atom --no-mods` starts without any.

## The file

```json
{
  "api": 1, "name": "studio", "version": "1.0.0", "description": "What it does",
  "commands": {
    "trace": {"description": "…", "prompt": "Trace {{args}} through the code."},
    "log": {"description": "…", "run": "git log --oneline -n \"${P_ARGS:-10}\""},
    "calm": {"description": "…", "do": ["/theme studio:day", "/effort low"]}
  },
  "tools": {"last": {"description": "For the model", "command": "git log -1 -- \"$P_PATH\"", "params": {"path": "A file"}, "timeout": 15}},
  "theme": {"glow": "#7fe3c0", "text": "#eef5f4"},
  "themes": {"day": {"accent": "#ff9d6c"}},
  "hooks": {
    "turn_end": "done",
    "tool_end": {"tools": ["edit", "write"], "run": "./lint \"$ATOM_PATH\"", "feedback": true, "timeout": 30}
  },
  "keys": {"f6": "/studio:log", "alt+t": "!cargo test", "ctrl+t": "text to insert"},
  "ui": {"brand": "studio", "mark": "◆", "status": {"run": "date +%H:%M", "every": 30}, "header": "{status}"},
  "instructions": "Added to every session's system prompt.",
  "skills": {"release": {"description": "When to load it", "text": ["# Releasing", "1. …"]}},
  "settings": {"theme": "studio", "effort": "high"}
}
```

Names: up to 24 lowercase letters, digits and single underscores. Texts, prompts and commands may be a string or an array of lines.

- **commands** need one of `prompt` (a draft; `"send": true` sends it at once), `run` (shell; what the user typed is `$P_ARGS`; the output joins the conversation) or `do` (1-8 slash commands). Typed as `/studio:trace`, or `/trace` if nothing else has that name.
- **tools** are for the model, as `mod__studio__last`. Every parameter is a required string in `$P_NAME`. They ask for approval.
- **theme** is `/theme studio`, **themes** are `/theme studio:day`. Colours: `glow` (replaces the model's own light, and with it accents and selections), `accent`, `text`, `muted`, `faint`, `cyan`, `blue`, `deep`, `pink`, `red`, `green`, `yellow`, `diff_add`, `diff_del`, `diff_hunk`, and the backgrounds `panel`, `select`, `card`. Dark backgrounds only: atom doesn't paint the terminal's own.
- **hooks**: `session_start`, `turn_start`, `tool_start`, `tool_end`, `turn_end`, `ask` (approval needed), `error`. Each is a line to show, an object, or a list of them. Object: `toast`, `run`, `show` (display the first line of output), `timeout` (10 seconds), and for tools `tools` (names, `mcp__*` works), `block` (`tool_start`: anything but exit 0 stops the tool, and the model reads why) and `feedback` (`tool_end`: the model reads the output).
- Hook commands get `$ATOM_EVENT`, `$ATOM_TOOL`, `$ATOM_PATH`, `$ATOM_COMMAND`, `$ATOM_OK`, `$ATOM_MESSAGE`, and all of it as JSON on stdin. Tool hooks hold up the tool: keep them quick.
- **keys**: `ctrl+` or `alt+` and a character, `shift+` for letters, or `f1`-`f12`. The value is a slash command, a `!shell command`, or text to insert. They win over atom's own keys, so don't take Ctrl+P, F2, F3 or F4 unasked.
- **ui**: `brand`, `mark`, `prompt` and `spinner` frames (each one column wide), `placeholder`, `thinking`, `header`, `footer` (replaces the key hints), `status`. Templates take `{model} {effort} {cwd} {branch} {context} {cache} {cost} {session} {status}`.
- **settings** are defaults: what the user saved wins. Secrets, `auto_accept`, `sandbox`, `mods`, `scratch_dir` and `searx_url` are refused.

## Do it well

- Shell is bash, or PowerShell on a Windows without Git Bash (`$env:P_PATH`). Quote every variable. Never put user input into code.
- Never put secrets in the file. Read them from the environment.
- A blocking hook is a guard rail, not a sandbox: a script can get around it.
- Check contrast: `muted` and `faint` must stay readable on black.
- Examples to start from: `atom mods browse`, then `atom mods install @aurora` (theme), `@gitline` (status, keys) or `@guard` (blocking hook).

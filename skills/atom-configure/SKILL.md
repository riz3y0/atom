---
name: atom-configure
description: Change atom's own settings, providers, MCP servers, skills and mods, safely.
---

# Configuring atom

First find the right place for the change. Prefer the first row that fits.

| The user wants | Do |
|---|---|
| another value for one setting, for good | edit `config.json`, or have them type `/settings KEY VALUE` |
| a change for this session only | your `settings` tool, `/model`, `/effort`, `/theme`, or a flag such as `--slim` |
| rules for how you work in this project | `AGENTS.md` in the repository |
| new looks, keys, commands, tools or hooks | a mod: load `atom-mods` |
| to teach you a way of working | a skill: `.atom/skills/NAME/SKILL.md` (used once the user runs `/skills trust`), or `atom skills add OWNER/REPO` |
| dictation set up, or better | load `atom-dictation` |
| outside tools | `mcp_servers` in `config.json` |

## Where things are

The config directory is `~/.config/atom` (`$XDG_CONFIG_HOME/atom`; on Windows `%APPDATA%\atom`).

- `config.json`: settings, providers, MCP servers. It holds secrets, so never print it whole: read only the keys you need.
- `mods/`: installed mods. Use `atom mods`, don't edit these.
- `skills/`: installed skills.

Data (sessions, history, scratch) is in `~/.local/share/atom`.

## Changing config.json

1. Read the key you want to change. Leave every other key exactly as it is.
2. Make the smallest edit, and check that the file is still valid JSON. atom refuses to start with a broken file.
3. Setting a key back to its default means removing it.
4. The file is read when atom starts. Tell the user to restart, or to type `/settings KEY VALUE`, which applies most settings at once. `/settings` lists all of them with their values.

Flags and environment variables win over the file, the file over what mods bring, and mods over the defaults. If a change seems to do nothing, look there first.

## Settings

- Model: `model`, `subagent_model`, `effort` (low, medium, high, xhigh, max), `adaptive_effort`, `fast`, `show_thinking`, `max_tokens`, `model_tier` (tiny, small, full).
- Behaviour: `auto_accept`, `sandbox`, `lsp`, `code_mode`, `mods`, `reminder_every`.
- Context: `context_mode` (auto, slim, cache), `compact_at`, `compact_cap`, `working_set`, `context_window`, `output_cap`, `read_lines`, `keepalive_min`, `cache_ttl`, `cache_retention`.
- Protocol: `wire`, `threads`, `fallbacks`, `eager_tools`.
- Looks: `theme`, `reduced_motion`, `expand_thinking`, `expand_tools`.
- Discord: `discord` shows the model, tokens and time on the user's Discord profile. It is public, so turn it on only when asked.
- Search: `brave_api_key`, `google_cse_key`, `google_cse_cx`, `tavily_api_key`, `searx_url`.
- Speech to text (ctrl+t): `stt_url`, `stt_key`, `stt_model`, `stt_mic`. To set them up load `atom-dictation`. Without them atom uses a Groq or Mistral key, or the Google login (Gemini), never OpenAI or ChatGPT. `stt_context` off sends only the audio.
- Files: `scratch_dir`, an absolute path or `~/…`.

Switches are `true` or `false`, numbers are numbers, the rest strings.

## Providers and servers

```json
{
  "providers": {"groq": {"auth": "openai", "base_url": "https://api.groq.com/openai/v1", "api_key": "$GROQ_API_KEY"}},
  "mcp_servers": {
    "docs": {"command": "npx", "args": ["-y", "some-server"]},
    "web": {"type": "http", "url": "https://example.com/mcp"}
  }
}
```

`auth` is `claude`, `anthropic`, `google`, `chatgpt` or `openai` (anything compatible). Signing in is `atom login`, which the user runs. `atom models` shows what works.

## Mods

`atom mods list`, `browse`, `install PATH|@name|github:owner/repo`, `show`, `enable`, `disable`, `update`, `remove`. Inside atom the same is `/mods …`, and it applies at once. A freshly installed or updated mod is off. Show the user what it runs before they enable it.

## Ask before you

- turn on `auto_accept` or turn off `sandbox`: both decide what runs without a question,
- change the provider, `base_url` or a key,
- enable somebody else's mod.

Write keys as `$ENV_VAR` references. Don't ask for a secret in the chat: have the user type `/settings brave_api_key …`, which is kept out of the history.

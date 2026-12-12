# Writing an Atom plugin

[Back to Atom](../README.md) · [Starter manifest](../examples/hello/atom-plugin.json) · [Staged review plugin](../examples/changes/atom-plugin.json)

An Atom plugin is one JSON file. It can add slash commands that draft prompts, shell tools the model can call, or both. The plugin manager works without a model login.

## Inside Atom

Type `/plugins ` to browse management commands. Press Tab to complete one. The `/mods` alias works too. Try these one at a time in the chat input.

```text
/plugins init studio
/plugins install studio
/plugins show studio
/plugins enable studio
/studio:explain main
```

Review the manifest before enabling it. Enable, disable, install, update and remove refresh the active commands and model tools immediately. Wait for active work to finish before making changes. Use `/plugins reload` to pick up changes made in another terminal.

## From your shell

Use a build from this checkout. The v0.1.0 download predates plugins.

```sh
cargo install --locked --path .
atom plugins init studio
atom plugins validate studio
atom plugins install studio
atom plugins show studio
```

Open `studio/atom-plugin.json` or read the installed copy printed by `show`. Review the prompts and shell commands. If you trust them, enable the plugin and start a session.

```sh
atom plugins enable studio
atom
```

Type `/studio:explain main` and press Enter. Atom places the expanded prompt in your editor. Edit it or press Enter again to send. To try the tool, ask the model to use `plugin__studio__greet` with your name.

Type `/plugins` to see the current session’s plugins, their versions, and the names of their commands and tools. Use `atom plugins list` in another terminal to see what the next session will load. Both `atom mods` and `/mods` are aliases.

## Review the staged diff

From this repository, install and inspect the second example.

```sh
atom plugins install examples/changes
atom plugins show changes
atom plugins enable changes
```

Start Atom in a Git repository with staged changes. Use `/changes:review` to draft a review request or `/changes:message emphasize migration risks` for a commit message. The summary tool runs Git against the index. The prompts ask the model to leave files alone. Review approvals as usual.

## Manifest API 1

Use a folder containing `atom-plugin.json` or supply the path to a JSON file directly. Installation copies the manifest alone. Commands run in Atom's workspace, so any external programs they use must already be installed.

```json
{
  "api": 1,
  "name": "history",
  "version": "1.0.0",
  "description": "Trace the history of a file",
  "commands": {
    "trace": {
      "description": "Explain the last change to a file",
      "prompt": "Use plugin__history__last to find the last commit touching {{args}}. Explain what changed."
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

- **Names** start with a lowercase ASCII letter. Use up to 24 lowercase letters, digits and single internal underscores. Windows device names are reserved. Each package can declare up to 32 commands and 32 tools. Keep the manifest below 128 KiB.
- **Commands** appear in slash completion as `/package:command`. Start the prompt with ordinary text. Atom substitutes the text after the command for each `{{args}}`. If the placeholder is absent, Atom appends the arguments as a separate paragraph.
- **Tools** appear to the model as `plugin__package__tool`. Each parameter is a required string. Unknown or missing arguments stop the call. The default timeout is 120 seconds, configurable from 1 to 600.
- **Shell values** are assigned to variables before the command runs. Use `"$P_PATH"` in Bash or Git Bash and `"$env:P_PATH"` in PowerShell. The example above uses Bash. Keep expansions quoted and avoid evaluating input as code.
- **Approvals** show the script and assigned values. Plugin tools use Atom’s shell runner and follow its sandbox, cancellation, and auto-accept settings. In code mode they remain direct model tools with their own previews. Calls through the Python bridge are refused.

## Manage trust and updates

Plugins are per user and apply across projects. Atom reads installed copies from the `plugins` subdirectory of its [config directory](manual.md). Opening a repository containing a plugin does not install it. Starting Atom runs no plugin initialization scripts.

A plugin can run commands with your permissions and see the same environment as other shell tools. Its description is shared with the model. Keep secrets out of manifests, prompts and arguments. Print mode, `--yolo` and interactive auto-accept can run tools without asking. Shell side effects are outside file checkpoints.

| Command | Effect |
| --- | --- |
| `atom plugins update studio` | Validate and replace the installed copy with the edited local manifest. The replacement starts disabled. |
| `atom plugins disable studio` | Retain the package and stop loading it in new sessions. |
| `atom plugins remove studio` | Delete the installed copy. Your source folder stays intact. |
| `atom --no-plugins` | Ignore installed plugins for one launch. Existing skills, MCP servers and project tools are unaffected. |

Other open sessions keep their own snapshots. Use `/plugins reload` in each session or restart Atom to refresh them.

## Catalog, colors and notifications

Use `/plugins browse` to search the bundled catalog. Try `/plugins install @dusk`, review it with `/plugins show dusk`, then run `/plugins enable dusk` and `/theme dusk`. Switch back with `/theme default`. Theme selection lasts for the current process.

For a public GitHub repository, use `/plugins install github:OWNER/REPO/PATH@REF`. Omit the path for a manifest at the repository root. Omit the ref to use HEAD or supply a commit hash to pin the download. Atom fetches only `atom-plugin.json` and installs it disabled. Updates also require fresh review and activation.

The [Dusk manifest](../examples/dusk/atom-plugin.json) shows the optional `theme` and `hooks` objects. Colors use six hexadecimal digits for `accent`, `cyan` and `muted`. Each hook takes a single notification string of up to 120 bytes. The available events are `turn_start`, `tool_end` and `turn_end`. Notifications display in the terminal without running shell commands.

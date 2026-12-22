<h1 align="center">viper</h1>

<p align="center">A minimal coding agent for the terminal, written in Rust.</p>

<p align="center">
  <a href="https://github.com/stephenberry/viper/actions/workflows/ci.yml"><img src="https://github.com/stephenberry/viper/actions/workflows/ci.yml/badge.svg" alt="CI"></a>
  <a href="https://github.com/stephenberry/viper/releases/latest"><img src="https://img.shields.io/github/v/release/stephenberry/viper" alt="Latest release"></a>
  <img src="https://img.shields.io/badge/rust-1.96%2B-orange" alt="Rust 1.96+">
  <a href="LICENSE"><img src="https://img.shields.io/github/license/stephenberry/viper" alt="MIT license"></a>
</p>

viper is modeled on [pi](https://github.com/earendil-works/pi) but keeps only the essentials:

- Claude 5.5 models built in, plus any model behind an Anthropic- or OpenAI-compatible API, such as a LiteLLM gateway
- Seven built-in tools: `read`, `write`, `edit`, `bash`, `grep`, `find`, `ls`
- Saved sessions with automatic compaction
- `AGENTS.md` instructions and skills

## Install

On Linux or macOS:

```bash
curl -fsSL https://raw.githubusercontent.com/stephenberry/viper/main/install.sh | sh
```

On Windows, in PowerShell:

```powershell
irm https://raw.githubusercontent.com/stephenberry/viper/main/install.ps1 | iex
```

viper keeps itself up to date: it installs new releases in the background, and the next start runs them. See [docs/install.md](docs/install.md) for installing a specific version, manual downloads, and building from source.

## Quick start

```bash
export ANTHROPIC_API_KEY=sk-ant-...
cd your/project
viper
```

Or start `viper` without a key and run `/login anthropic`. To use a LiteLLM gateway, see [Setting up a model provider](docs/install.md#setting-up-a-model-provider).

The default model is Claude Opus 5.5 with `high` thinking. `viper --list-models` shows every configured model.

> [!WARNING]
> viper does not ask before running tools, including `bash`.

## Usage

| Command | What it does |
|---|---|
| `viper` | Start the interactive UI |
| `viper -c` | Continue the latest session in this directory |
| `viper -r` | Pick a session to resume |
| `viper -p "prompt"` | Print the final response and exit |
| `viper --mode json "prompt"` | Stream agent events as JSON lines |
| `viper --mode rpc` | Drive viper over stdin/stdout ([protocol](docs/rpc.md)) |

Attach files with `@`, for example `viper @src/main.rs "explain this"`. In the interactive UI, typing `@` lists matching project files (↑↓ to choose, Tab or Enter to insert), and files mentioned this way are attached when you send; a directory or `@name` that is not a file stays plain text. In print and JSON modes, piped stdin is added to the prompt. Run `viper --help` for all options.

### Interactive UI

Output goes to your terminal's normal scrollback, so scrolling and copying work as usual.

| Key | Action |
|---|---|
| Enter | Send. While the agent works, steer it instead |
| Alt+Enter | Queue a follow-up for when the agent finishes |
| Esc | Interrupt |
| Shift+Enter or Ctrl+J | New line |
| Shift+Tab | Cycle the thinking level |
| Ctrl+L | Pick a model |
| Ctrl+G | Edit the message in `$VISUAL` or `$EDITOR` |
| Ctrl+V | Paste an image (or drag an image file in) |
| Ctrl+P | Expand a large paste, which is shown collapsed as `[pasted N lines]` |

Type `!command` to run a shell command and share its output with the model, or `!!command` to run it without sharing.

### Slash commands

| Command | What it does |
|---|---|
| `/model [query]` | Pick a model, or switch straight to one matching `query` |
| `/thinking [level]` | Pick a thinking level, or set one directly |
| `/new` | Start a new session |
| `/resume` | Pick a saved session to resume |
| `/session` | Show the session's file, message counts, context size, tokens, and cost |
| `/name <name>` | Name the session |
| `/compact [focus]` | Compact the context now, optionally telling the summary what to focus on |
| `/autocompact <size>\|auto\|off\|on` | Set when auto-compaction runs for the current model, such as `/autocompact 300k` |
| `/cache long\|short` | Keep the prompt cache for an hour (`long`, the default) or 5 minutes (`short`); `1h` and `5m` also work. Bare `/cache` shows the current setting |
| `/budget [provider]` | Show a provider's spend and remaining budget (by default the current model's provider) |
| `/login <provider>` | Save a provider's base URL and API key |
| `/logout [provider]` | Delete the API keys saved by `/login`, for one provider or all of them |
| `/sync-models <provider>` | Add a provider's new server models to `models.json` |
| `/skill:name` | Load a skill explicitly |
| `/copy` | Copy the last response to the clipboard |
| `/hotkeys` | Show keyboard shortcuts |
| `/help` | Show commands |
| `/quit` | Exit viper |

`/model`, `/thinking`, `/autocompact`, and `/cache` save your choice to the global settings.

## Instructions and skills

viper adds `AGENTS.md` files to the system prompt: the global one in `~/.viper`, then one from each directory between the filesystem root and the working directory. `AGENTS.override.md` takes precedence over `AGENTS.md`, and `CLAUDE.md` is used when neither exists.

Skills use the [Agent Skills](https://agentskills.io/specification) format. The model sees each skill's name and description and reads the full skill when a task calls for it; `/skill:name` loads one explicitly. viper finds skills in `.viper/skills` and `.agents/skills` from the working directory up to the repository root, and in `~/.viper/skills` and `~/.agents/skills`.

## Sessions

Sessions are saved in `~/.viper/sessions/`. When the context nears the model's limit, viper summarizes older messages and keeps recent ones verbatim; the full history stays in the session file. Run `/compact` to do this on demand, or `/autocompact 300k` to compact earlier and keep long sessions cheaper.

## Configuration

Settings, providers, and API keys live in `~/.viper`. See [docs/configuration.md](docs/configuration.md) for LiteLLM models, settings, and compaction options.

## Development

`cargo test` runs the tests. CI also checks `cargo fmt` and `cargo clippy`, tests on Linux, macOS, and Windows, and runs the installers against the latest release.

To release, set `version` in `Cargo.toml`, commit, and push a matching tag (`git tag v0.2.0 && git push origin v0.2.0`).

## License

[MIT](LICENSE)

# Configuration

viper keeps everything in `~/.viper` (override with `VIPER_DIR`):

| Path | Purpose |
|---|---|
| `settings.json` | Settings; merged with `<project>/.viper/settings.json` |
| `models.json` | Providers and models; no secrets, safe to share |
| `auth.json` | API keys saved by `/login`, readable only by you |
| `AGENTS.md` | Instructions added to every session |
| `skills/` | User skills |
| `sessions/` | Saved sessions, grouped by working directory |

## API keys

`/login <provider>` asks for the provider's base URL and API key, checks the key by listing the server's models, and saves the key to `auth.json` (mode 0600) and the URL to `models.json`. A key the server rejects is not saved. Logging in also removes any plaintext `apiKey` for that provider from `models.json`. Without any key, the interactive UI still starts so you can run `/login`.

`/logout` deletes every key saved by `/login`, for example when you finish on a computer account you share, and `/logout <provider>` deletes only that provider's. Either also stops using a matching key given with `--api-key`. Base URLs and models stay in `models.json`. Keys set in the environment or in `models.json` are not touched; `/logout` lists any that viper can still use. Other viper sessions that are already running keep a deleted key until they exit.

viper looks for a provider's key in this order:

1. `--api-key`
2. `auth.json`
3. `apiKey` in `models.json`
4. `ANTHROPIC_API_KEY` or `ANTHROPIC_AUTH_TOKEN` (built-in `anthropic` provider only)

`apiKey` and header values in `models.json` accept `$VAR` or `${VAR}`, `!command` (the command's output, run per request), or a literal.

## Anthropic

The built-in `anthropic` provider reads `ANTHROPIC_API_KEY` (or `ANTHROPIC_AUTH_TOKEN`, sent as a bearer token) and honors `ANTHROPIC_BASE_URL`. To set its URL or key in `models.json`:

```json
{
  "providers": {
    "anthropic": { "baseUrl": "https://api.anthropic.com", "apiKey": "$MY_ANTHROPIC_KEY" }
  }
}
```

Without a `models` list, only `baseUrl`, `apiKey`, `authHeader`, `headers`, `budgetUrl`, and `maxRequestBytes` apply. Adding a `models` list under `anthropic` replaces the built-in models with the ones listed.

## LiteLLM and other providers

Any server with an Anthropic-compatible or OpenAI-compatible API can be added as a provider under a name of your choosing. The examples below use a LiteLLM gateway, which can front models from many vendors.

The quickest setup is `/login litellm`, which also adds the gateway's models (see [Setting up a model provider](install.md#setting-up-a-model-provider)). You can also list models yourself. Each model reaches the gateway through either its Anthropic-compatible endpoint (`/v1/messages`) or its OpenAI-compatible endpoint (`/v1/chat/completions`), chosen per model with `api`:

```json
{
  "providers": {
    "litellm": {
      "baseUrl": "http://localhost:4000",
      "api": "openai-completions",
      "models": [
        { "id": "claude-opus-5-5", "api": "anthropic-messages" },
        { "id": "claude-opus-5-5", "alias": "claude-opus-5-5-openai", "name": "Claude Opus 5.5 (OpenAI API)" },
        { "id": "claude-sonnet", "base": "claude-sonnet-5-5", "api": "anthropic-messages" },
        { "id": "gpt-5", "contextWindow": 400000, "reasoning": "effort", "thinkingLevels": ["low", "medium", "high"] }
      ]
    }
  }
}
```

A model whose id names a built-in Claude model inherits its context window, output limit, thinking support, image support, and prices. The id can match exactly, after the last `/` (`anthropic/claude-opus-5-5`), or after the last `.` (Bedrock's `us.anthropic.claude-opus-5-5`). Use `base` to inherit from a built-in model under a different name. viper supports Claude 5.5 and newer: older Claude models (such as `claude-sonnet-5` or `claude-opus-4-8`) are left out of the model list, refused by `--model` and `/model`, and skipped by `/sync-models`. Fields you set override inherited ones, which matters when a gateway prices or limits a model differently.

Models are identified as `provider/id`. To list the same gateway model twice (for example through both endpoints), give one an `alias`: viper selects it as `provider/alias` and still sends `id` to the gateway.

### Syncing models

`/sync-models <provider>` (or `viper --sync-models <provider>`) lists the server's models (`GET /v1/models`) and adds the ones `models.json` does not have yet. With LiteLLM, each new entry also gets the context window, output limit, prices, and image and reasoning support that the gateway reports. Models named after a built-in Claude model keep the provider's `api` and inherit the rest; other models use `openai-completions`. Existing entries are never changed, and configured models the server no longer lists are only reported. LiteLLM's higher prices for long prompts (`…_above_200k_tokens`) become `longPrompt`.

Opening the model selector (`/model` or **Ctrl+L**) also syncs, in the background, each provider with an API key that has not been synced this session, so models a gateway gains after `/login` appear without running `/sync-models`. The selector opens right away and lists new models when they arrive; a failed sync shows a short notice. The built-in `anthropic` models are not synced this way.

### Fields

**Provider:** `baseUrl`, `apiKey`, `api` (`anthropic-messages` or `openai-completions`), `authHeader` (`bearer`, the default for custom providers, or `xapikey`), `headers`, `budgetUrl` (see [Budgets](#budgets)), `maxRequestBytes` (see [Request size limits](#request-size-limits)).

**Model:** `id`, `alias`, `name`, `base`, `api`, `contextWindow`, `maxTokens`, `reasoning` (`adaptive`, `effort`, `none`), `thinkingLevels`, `images`, `cost` (`input`, `output`, `cacheRead`, `cacheWrite` in dollars per million tokens, plus an optional `longPrompt` with the same fields and `above`: the prompt length in tokens past which its prices apply to the whole request), `cacheControl`, `eagerInputStreaming`, `headers`, and `extraBody` (fields merged into every request body).

## Budgets

If your gateway caps how much a key may spend, `/budget` shows what you have spent and have left. viper asks the gateway with the provider's API key, trying `/me/budget` and then LiteLLM's `/key/info` on the host of `baseUrl`, and reads LiteLLM's field names (`spend`, `max_budget`, `budget_duration`, `budget_reset_at`, and `remaining` if present), at the top level or under `info`.

If your gateway reports the budget elsewhere, set `budgetUrl` on its provider: a full URL is used as is, and a path such as `/budget/info` is on the host of `baseUrl`.

```json
{
  "providers": {
    "litellm": { "baseUrl": "https://litellm.example.com", "budgetUrl": "/budget/info", "models": [] }
  }
}
```

`/budget` checks the current model's provider; `/budget <provider>` checks another.

## Request size limits

A gateway behind a proxy may reject large requests with HTTP 413; nginx, for example, accepts 1 MB by default. Images make requests large, since every request repeats the images read so far. When a provider rejects a request as too large, viper keeps that provider's requests under a lower limit until viper exits: it leaves out images, oldest first, each replaced by a note, and retries until the request is accepted. Images read or attached afterwards, including those sent over RPC, are scaled to at most half the limit. When no images are left to drop, viper compacts the conversation and retries.

If you know the limit, set `maxRequestBytes` on the provider so the first request already fits:

```json
{
  "providers": {
    "litellm": { "baseUrl": "https://litellm.example.com", "maxRequestBytes": 1000000, "models": [] }
  }
}
```

## Settings

`settings.json` with its defaults:

```json
{
  "defaultModel": "anthropic/claude-opus-5-5",
  "defaultThinkingLevel": "high",
  "tools": ["read", "bash", "edit", "write", "grep", "find", "ls"],
  "compaction": { "enabled": true, "reserveTokens": 16384, "keepRecentTokens": 20000, "autoCompactWindow": null },
  "retry": { "enabled": true, "maxRetries": 3, "baseDelayMs": 2000 },
  "shellPath": null,
  "appendSystemPrompt": null,
  "skillPaths": [],
  "enableSkills": true,
  "hideThinking": false,
  "toolOutputLines": 10,
  "autoUpdate": true,
  "cacheRetention": "long",
  "cacheWarming": "streaming"
}
```

Picking a model or thinking level in the interactive UI (`/model`, `/thinking`, **Ctrl+L**, **Shift+Tab**) saves it as the default. Resuming a session and RPC commands do not.

`modelSettings` holds per-model settings keyed by `provider/model-id`; `/autocompact` writes `autoCompactWindow` there.

`retry` covers transient API failures (rate limits, overload, server errors, dropped connections), which are retried with exponential backoff as long as no output has streamed yet.

`cacheRetention` and `cacheWarming` control prompt caching for models with `cacheControl` (see [Prompt caching](#prompt-caching)). `/cache long` or `/cache short` changes `cacheRetention` from the interactive UI.

`autoUpdate: false` stops viper from installing new releases itself; it then only says when one is available (see [Updating](install.md#updating)).

## Prompt caching

For models with `cacheControl` (on by default for known Claude models, directly or through a gateway, and for any model on the `anthropic-messages` API), each request marks the system prompt, the end of the previous request, and the conversation so far for caching, and the next request reads them from the cache at a tenth of the input price or less instead of paying for them again. The footer shows uncached input (↑), output (↓), cache reads (R), and cache writes (W) separately.

A cache entry expires an hour after it was last used; writing it costs 2x the input price. `"cacheRetention": "short"` (or `/cache short`) keeps entries for 5 minutes instead, at 1.25x the input price per write, which is cheaper when you rarely pause for more than a few minutes between messages. The hour pays off when you step away to wait on a build or test run, since an expired cache means writing the whole conversation again. Some gateway routes ignore the one-hour lifetime and write five-minute entries; viper sees this in the reported usage, and prices and refreshes those entries as five-minute ones.

When a tool call runs longer than the cache lasts, the next request would have to write the whole conversation to the cache again. With `"cacheWarming": "streaming"` (the default), viper refreshes the cache shortly before it expires by repeating the last request with a one-token reply, but only when that is expected to save at least $0.05. Refreshes count toward the session's cost; `"off"` turns them off. They are skipped for models without prices and gateway models with thinking on, whose cache a repeated request might not reuse.

After a long pause the cache has expired, and the next message pays to write the whole conversation to the cache again. When that costs at least $0.25 more than reading it would have, a warning under the input shows the cost, so you can run `/compact` first to shrink the context.

## Skills

Besides the default locations, viper loads skills from the directories in `skillPaths`. `enableSkills: false` (or `--no-skills`) turns skills off. A skill with `disable-model-invocation: true` in its frontmatter is hidden from the model and only runs through `/skill:name`.

## Compaction

When the context comes within `reserveTokens` of the model's window, viper summarizes older messages into a structured checkpoint and keeps roughly the last `keepRecentTokens` verbatim. The summary request repeats the conversation's own request up to the cut, so it reuses the prompt cache. If the kept messages start partway through a long turn, the summary also records the request that started it so the request is not lost. Kept messages are sent without their thinking blocks, since the model only accepts those with the history they followed. If a request overflows the context anyway, viper compacts and retries once, shortening tool output in the summary request if that overflows too. The full history always stays in the session file.

`/autocompact` changes when this happens:

| Command | Effect |
|---|---|
| `/autocompact 300k` | Compact the current model at 300k tokens instead of near its full window, keeping long sessions on large-window models cheaper. Accepts 100k to 1M (`300k`, `1M`, or `300` for thousands), capped by the window. Saved per model. |
| `/autocompact auto` | Return the current model to the default |
| `/autocompact off`, `on` | Turn auto-compaction off or on for all models (`compaction.enabled`) |
| `/autocompact` | Show the current setting |

Setting a size also turns auto-compaction back on. `compaction.autoCompactWindow` sets a default size for models without their own. The footer shows `compact at <size>` when a size is set.

## Tool output

`read` and `bash` output is cut at 2000 lines or 50KB. `bash` keeps the end and saves the full output to a temp file whose path is given to the model. `grep`, `find`, and `ls` stop at 100 matches, 1000 results, and 500 entries respectively (the model can raise this with `limit`), or 50KB. `grep` and `find` stay on one filesystem and stop after 30 seconds, returning what they found. Consecutive read-only calls (`read`, `grep`, `find`, `ls`) run concurrently.

`toolOutputLines` sets how many lines of each tool's output the interactive UI shows.

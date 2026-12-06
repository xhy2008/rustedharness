# RustedHarness

An autonomous coding agent written in Rust, with anchored file editing, a
terminal UI, a web UI, and an optional Tauri desktop shell.

The implementation follows the RustedHarness PRD v1.7 (2026-10-23). It speaks
the OpenAI Chat Completions API (including compatible local servers), runs an
agent loop with tools, and keeps every frontend on the same typed event and
command protocol.

## Workspace

| Crate | Purpose |
| --- | --- |
| `rustedharness-core` | Provider, agent loop, tools, Hashline editing, LSP/MCP clients, sessions, compaction, code index |
| `rustedharness-cli` | `rustedharness` binary: TUI plus `run`, `tui`, `lsp`, `sessions`, `config` |
| `rustedharness-tui` | Full-screen ratatui interface |
| `rustedharness-web` | `rustedharness-web` binary: Axum REST + WebSocket server and embedded UI |
| `rustedharness-gui` | `rustedharness-gui` binary: optional Tauri 2 desktop shell; reuses the web UI over a loopback socket |

All frontends consume `HarnessEvent` and send `HarnessCommand`. Each frontend is
its own binary and does not link the other frontends: the TUI binary has no axum
or web assets, the web binary has no ratatui/crossterm, and the GUI crate is
excluded from `default-members` so a normal build needs no webview libraries.

## Requirements

- Rust 1.85 or newer (edition 2021).
- A provider and model in `models.json`; API keys may be literals or use
  `$ENV` interpolation. There is no built-in provider or default model: the
  first configured model is selected when `model` is unset.
- Optional: language servers for semantic code intelligence. The agent falls
  back to a built-in name-based index when none is available.

## Quick start

```sh
cargo build --release
# Every Windows executable (`rustedharness`, `rustedharness-web`,
# `rustedharness-gui`) embeds the shared icon from `crates/gui/icons/`, so
# Explorer, the taskbar and shortcuts show the application icon.
export OPENAI_API_KEY=sk-...

# Create ~/.rustedharness/config.json and models.json
./target/release/rustedharness config init
# Then add a provider/model to models.json. Setting `model` in config.json
# pins the default; otherwise the first configured model is used.
# With no model at all, the TUI shows `None` and `run` exits with a prompt.

# One-shot, headless
./target/release/rustedharness run "Add a test for the parser and run it"

# Streaming REPL (no TUI)
./target/release/rustedharness run

# Full-screen terminal UI (the default when no subcommand is given)
./target/release/rustedharness tui

# Web UI: http://127.0.0.1:8787 (separate binary, no TUI dependencies)
./target/release/rustedharness-web --token "$RUSTEDHARNESS_TOKEN"

# Optional desktop shell (needs platform webview libraries)
cargo run -p rustedharness-gui --features desktop
```

`--cwd DIR` anchors the workspace (R4) and `--model MODEL` overrides the agent
model for any subcommand. `MODEL` may be `provider/model` or a bare model id
that is unique across the configured providers. `run --json` emits one JSON
event per line, and `run --resume <id>` continues a saved session. `run --yes`
approves language server downloads without prompting.

## Configuration

Configuration lives in `~/.rustedharness` by default. Override the directory
with `RUSTEDHARNESS_DIR`, which keeps config, sessions and downloaded language
servers together:

| Path | Purpose |
| --- | --- |
| `config.json` | Model choice (optional) and harness settings |
| `models.json` | Providers, endpoints and their models (Pi-style) |
| `mcp.json` | Optional MCP servers shared by every project |
| `sessions/` | Append-only JSONL sessions |
| `lsp/` | Cached language-server installations |

The L0 tree-sitter index is the one piece of state that belongs to a workspace
rather than to the user: it lives in `<workspace>/.rustedharness/index.sqlite`
and the directory writes its own `.gitignore` (`*`), so it never shows up in
`git status`. A read-only workspace falls back to an in-memory index.

`rustedharness config init` creates `config.json` and `models.json` without
overwriting existing files. There is no built-in provider or model: until one
is configured, the TUI shows `None`, `run` exits with a configuration prompt,
and `config models` prints `default: None`. Once `models.json` has a model and
`config.json` sets no `model`, the first configured model is selected
automatically. `config path` prints every path,
`config show` prints the effective configuration with credentials redacted,
`config models` lists the resolved model catalog, and
`config edit [config|models]` opens the file in `$VISUAL`/`$EDITOR` (or the
platform default).

`--config PATH` accepts a `config.json`, a `models.json`, or a directory
containing both.

### models.json

Declare as many providers as you like. A model is selected as
`provider/model`; bare ids are accepted when they are unique. Model ids that
contain slashes (for example OpenRouter ids) can be used as-is when unique, or
prefixed with their provider. The example below is illustrative; this harness
does not ship any of these providers or models by default.

The TUI can do this for you: `/model` ends with **Add model...**, a
full-screen form for a base URL and API key. Enter fetches `GET {base}/models`,
lists what the endpoint serves (with context window and output cap when the
provider reports them), and writes the provider and the chosen model into
`models.json` — creating the provider entry from the URL host, e.g.
`https://api.deepseek.com/v1` becomes `deepseek`. Endpoints without a model
list fall back to typing the id. The new model is selected immediately: the
agent reloads `models.json` and rebuilds its provider router, so no restart is
needed. The key is stored in plain text in `models.json`.

```json
{
  "providers": {
    "openai": {
      "name": "OpenAI",
      "baseUrl": "https://api.openai.com/v1",
      "api": "openai-completions",
      "apiKey": "$OPENAI_API_KEY",
      "models": [
        { "id": "gpt-4o", "contextWindow": 128000 },
        { "id": "gpt-4o-mini", "contextWindow": 128000 }
      ]
    },
    "gpt-responses": {
      "name": "OpenAI Responses",
      "baseUrl": "https://api.openai.com/v1",
      "api": "openai-responses",
      "apiKey": "$OPENAI_API_KEY",
      "models": [
        { "id": "gpt-5", "contextWindow": 400000, "reasoning": true }
      ]
    },
    "deepseek": {
      "name": "DeepSeek",
      "baseUrl": "https://api.deepseek.com/v1",
      "apiKey": "$DEEPSEEK_API_KEY",
      "headers": { "X-Title": "RustedHarness" },
      "compat": {
        "supportsDeveloperRole": false,
        "maxTokensField": "max_tokens"
      },
      "models": [
        { "id": "deepseek-chat", "contextWindow": 128000 },
        { "id": "deepseek-reasoner", "contextWindow": 128000, "reasoning": true }
      ]
    },
    "ollama": {
      "baseUrl": "http://127.0.0.1:11434/v1",
      "apiKey": "ollama",
      "models": [
        { "id": "qwen2.5-coder:7b", "contextWindow": 32768 }
      ]
    }
  }
}
```

`apiKey` and header values accept a literal, `$NAME`/`${NAME}` environment
interpolation (`${NAME:-default}` for a fallback, unset variables expand to
nothing), or `!command` output. `$$` and `$!` produce literal `$` and `!`.
Local endpoints may use a dummy key or omit it.

Provider fields: `name`, `baseUrl`, `api` (`openai-completions` or
`openai-responses`), `apiKey`, `headers`, `compat`, and `models`. Pi-style
JSONC comments and trailing commas are accepted. `$schema` is ignored.
Model fields: `id`, `name`, `contextWindow` (optional), `maxTokens`
(optional output cap), and `reasoning`. A model entry with an existing id
replaces it; new entries are appended. A provider with an empty `baseUrl` is
treated as disabled. When a model omits `contextWindow`, `config.json`'s
`contextWindow` is used; if that is unset too, the harness assumes a 128k window
so the status line and automatic compaction still work.

`api` selects the wire protocol:

- `openai-completions` (default) — `POST {baseUrl}/chat/completions`.
- `openai-responses` — `POST {baseUrl}/responses`. The Responses backend maps
  the agent transcript to `input` items and `instructions`, flattens function
  tools, and uses `async-openai` in BYOT mode to stream
  `response.output_text.*`, `response.reasoning_*` and
  `response.function_call_arguments.*` events, reading `input_tokens` /
  `output_tokens` from `usage`. Reasoning items are not replayed between turns,
  so stateless use does not require server-side response storage.

`compat` uses Pi's field names and auto-detection: `supportsStore`,
`supportsDeveloperRole`, `supportsUsageInStreaming`, `supportsFinishReason`,
`maxTokensField`, `requiresToolResultName`,
`requiresAssistantAfterToolResult`, `requiresNonNullAssistantContent`,
`requiresToolsWithToolHistory`, and
`requiresReasoningContentOnAssistantMessages`. The defaults follow Pi:
`maxTokensField` is detected from the endpoint, streaming usage defaults on,
the developer role is used for OpenAI Chat Completions reasoning models (and
for Responses), and DeepSeek gets empty `reasoning_content` on replayed
assistant messages. `reasoning_content` is replayed automatically when present.
`tool_choice` and `parallel_tool_calls` are not emitted from `models.json`;
Pi only sends them from request options, so the default request omits them.
There is no automatic field-degradation retry: if a gateway rejects a field,
the provider returns the error and the request is not retried.

Higher-level Pi compat fields that depend on thinking levels, strict/grammar
tools, prompt-cache markers, routing, or Anthropic-specific message blocks are
not implemented yet: `thinkingFormat`, `chatTemplate*`, `openRouterRouting`,
`vercelGatewayRouting`, `zaiToolStream`, `cacheControlFormat`,
`promptCacheKeyMode`, session-affinity headers, `thinkingTokenBudget*`,
`supportsStrictMode`, `supportsOpenAIGrammarTools`, and the mid-conversation
tool/system flags. They are ignored rather than emitted with guessed values.

Pi's advanced model fields (`input`, `inputLimits`, `cost`, `promptCache`,
`samplingParams`, model-level `api`/`baseUrl`/`headers`/`compat`) and provider
`oauth`/`authHeader`/`modelOverrides` are currently ignored; basic provider
and model selection loads unchanged.

### config.json

```json
{
  "agent": {
    "maxTurns": 100,
    "compactThreshold": 0.8,
    "keepRecentTurns": 8,
    "compactStripContext": true,
    "sendRecentTurns": 16,
    "stripContent": "toolOutputAndThinking",
    "thinking": "medium",
    "compactThinking": "off",
    "temperature": 0.2,
    "chaseLimit": 3,
    "maxOutputTokens": 8192,
    "rateLimitRetries": 5,
    "httpIdleTimeoutMs": 0,
    "showCacheMissNotices": true
  },
  "search": {
    "backend": "bing",
    "braveApiKey": "$BRAVE_API_KEY",
    "searxngUrl": "https://searx.example.com"
  },
  "edit": {
    "anchorWidth": 2,
    "maxOpsPerCall": null,
    "diagnosticsTimeoutMs": 2000
  },
  "image": {
    "maxEdge": 1568
  },
  "tui": {
    "glyphs": "unicode"
  },
  "shell": {
    "prefer": "powershell",
    "timeoutMs": 30000,
    "activityTimeoutMs": 300000,
    "maxOutputBytes": 1048576,
    "ptyRows": 50,
    "ptyCols": 200
  },
  "lsp": {
    "enabled": true,
    "autoDownload": true,
    "allowDownloadsNoninteractive": false,
    "idleTimeoutSecs": 600,
    "maxRestarts": 3,
    "requestTimeoutMs": 5000,
    "downloads": {
      "rust-analyzer": { "version": "2026-11-02" }
    }
  },
  "mcp": {
    "enabled": true,
    "deny": [],
    "callTimeoutMs": 30000
  },
  "web": {
    "host": "127.0.0.1",
    "port": 8787
  }
}
```

`lsp.downloads.<server>` is optional and only overrides the default flow:
`version` pins a tag instead of taking the newest release, `url` replaces the
whole URL (a mirror), `binary` and `archive` describe an unusual layout.

`model` and `compactModel` may point at different providers; the backend routes
each request independently. The example intentionally omits both: omit `model`
to start without one, and the TUI shows `None` with a configuration prompt;
headless `run` exits with the same prompt. `compactModel` is optional too:
leaving it unset (or choosing `None` in `/settings`) summarises with the main
model. `contextWindow` is an optional fallback for models that do not declare
one; the built-in fallback is 128000. `agent.maxOutputTokens` is the fallback
when a model has no `maxTokens`.
Environment variables `RUSTEDHARNESS_MODEL`, `RUSTEDHARNESS_COMPACT_MODEL`, and
`RUSTEDHARNESS_PROVIDER` override the file.

`tui.glyphs` is `unicode` (rounded frame) or `ascii`. A terminal draws the
cells we write with the font it was started with and nothing in a TUI can change
that font, so on a console whose font has no box-drawing or braille glyphs the
frame comes out as tofu, as a bitmap fallback, or one column wider than the
layout measured. `ascii` draws the frame with `+ - |`, uses `-` for rules and
folds every decorative glyph to plain text - including box drawing and block
elements, so a `tree` listing or a progress bar from tool output keeps its shape
instead of disappearing; `/settings` has the same row and applies it
immediately. The font itself stays the terminal's setting.

`config show` redacts inline keys and header values.

## Agent behavior

The loop streams assistant text and reasoning, executes tool calls, feeds
results back, and repeats until the model stops or a limit is reached.
Cancellation is cooperative. After edits, language-server diagnostics are
appended to the tool result.

- **Model routing**: `model` drives the loop; an optional `compactModel` is
  used for summaries **and for reading web pages** (`read` a URL with a
  `prompt` asks it to answer, in a separate cold-cache call). Each request is
  routed to the provider that owns its model, so the two roles can live on
  different providers. `agent.thinking` (`off`, `low`, `medium`, `high`,
  `xhigh` or `max`, default `medium`) is the reasoning effort sent with normal
  agent requests. It is only sent when the chosen model has `"reasoning": true`
  in `models.json`, so a model without that flag is never sent a field it may
  reject; with it, providers such as Agnes stream `reasoning_content` and the
  TUI shows the foldable thinking block. The root `/settings` menu has a
  `thinking` row. When
  `compactModel` is unset (the default), compaction uses the main model and
  sends the live system prompt, tool catalog and old messages unchanged, so
  the provider can serve the whole prefix from prompt cache. A separate model
  starts cold. When `agent.compactStripContext` is on, `sendRecentTurns`
  controls how many recent user turns of the summarised transcript are sent in
  full; older turns lose the content selected by `stripContent` (`none`,
  `toolOutput`, or
  `toolOutputAndThinking`). `keepRecentTurns` separately controls how many
  turns stay verbatim after compaction. `compactThinking` asks for a reasoning
  effort on the summary request (`off`, `low`, `medium`, `high`, `xhigh` or
  `max`) and applies to both compaction paths; `off` sends no effort field, and
  the value is only sent when the compaction model declares `reasoning` and its
  provider accepts `reasoning_effort`. `/settings` opens a compaction submenu
  for all of these. Auto-compaction is always on. Changes apply immediately and
  are written to `config.json`.
- **Slow providers**: provider requests have no timeout. The turn is still
  cancellable at any time, including while waiting for the first byte, so a
  free API that trickles can be interrupted with Esc/Ctrl+C. Set
  `agent.httpIdleTimeoutMs` (milliseconds) to give up instead when nothing
  arrives for that long; `0` keeps waiting forever.
- **Cache notices**: when a turn re-bills prompt tokens the previous turn had
  already cached, a notice reports the missed tokens plus the gap since the
  previous request and whether the model changed. Providers neither explain the
  miss nor publish a cache lifetime, so no lifetime is assumed or configured.
  `agent.showCacheMissNotices` (default `true`) turns the notices off.
- **429 retries**: rate-limited responses (HTTP 429 / `resource_exhausted`)
  retry for up to `agent.rateLimitRetries` attempts, three seconds apart. The
  settings panel offers 5, 15, 30, 50 and 100; the gap is fixed, so a
  rate-limited provider is never hammered faster than one request per three
  seconds. Quota/credit exhaustion is terminal and never retried.
- **Compaction**: when the provider-reported context size reaches 80% of the
  active model's `contextWindow`, the transcript is replaced by a five-section
  summary (goal, done, constraints, pending, pitfalls). The most recent turns
  are kept verbatim.
- **Token accounting**: counts come exclusively from the `usage` object returned
  by the provider; nothing is estimated or tokenized locally. If a gateway omits
  `usage`, the harness warns once and reports no invented numbers.
- **Mission**: `mission` states the final goal of the session in one sentence.
  While a goal is stated and not marked done, a model that stops without
  finishing gets a bounded chase message (at most `chaseLimit` times). There is
  no step list to maintain: the goal and whether it is reached are the whole
  state.
- **Project instructions**: the system prompt ends with the contents of
  `AGENTS.md` from the workspace root, or - when the workspace has none - from
  `~/.rustedharness/AGENTS.md`. The workspace file wins outright rather than
  being merged, and no parent directory is searched, so it is always clear
  which file the model is following. The file is re-read whenever the config is
  reloaded (`/settings` changes, `/model`, cwd switch).
- **Long output**: some tools return a log rather than a value - the shell,
  `await`, `lsp` diagnostics and `web_search`. Past 128 KiB their result is not
  put in the conversation at all: the full text is written to
  `<temp>/rustedharness-logs/<time>-<tool>-<call>.log`, the model is given that
  path, and it reaches the content with `grep` and `read` like any other file.
  Nothing is cut off, so the far end of a build log - where the failure is - and
  the last diagnostics of a file both survive; logs older than a day are deleted
  as new ones are written. The other tools (`read` above all) are truncated at
  256k characters instead, because there the result *is* the answer the model
  asked for and a copy on disk would only make it fetch the same bytes twice.
  The resolver grants the agent the temp directory for exactly this, and that
  grant is the only place outside the workspace it can touch.
- **Images**: `read` attaches png, jpeg, gif, webp, bmp and ico images instead
  of dumping bytes, and the harness forwards it as a user message with the image, since
  providers only accept images from that role. An image whose longest edge is
  over `image.maxEdge` pixels (default 1568, `/settings` -> **image size**, and
  the unit is pixels, not bytes) is scaled down to that edge with the aspect
  ratio kept - JPEG to JPEG, everything else to PNG - and the tool result says
  it did. Images that already fit are passed through untouched, animated GIFs
  included.
- **Rollback**: `/rollback` lists the user inputs of the current session; the
  chosen one becomes the end of the conversation and every message after it is
  deleted from the session file. Nothing is cut until the choice is confirmed a
  second time, and unlike pi's `/tree` there is no branch to return to.
- **Sessions**: append-only JSONL under `~/.rustedharness/sessions` in pi's
  v3 format, with torn-tail recovery, pruning, and unique-prefix lookup. Saved
  sessions can be resumed from the CLI, TUI, or web UI; compaction records are
  replayed so the resumed transcript matches the compacted view.
  The layout is pi's, so `session.dir` can point at `~/.pi/agent/sessions` and
  both tools open the same files: `<dir>/--<encoded cwd>--/<timestamp>_<id>.jsonl`.
  What pi records as noise is deliberately left out - failed API calls (stored
  by pi as empty error messages), per-switch `model_change` history (we keep one
  model snapshot), and frontend commands such as `/model x` entered in the
  composer.
- **Workspace anchoring (R1–R4)**: relative paths resolve against the session
  workspace; absolute paths outside it are rejected. Symlinks are resolved
  before the check. Every tool is auto-allowed except a would-be R4 escape.

### Tools

| Tool | Description |
| --- | --- |
| `read` | Read text ranges from files, list a directory, attach an image, or fetch an `http(s)` URL as markdown. |
| `write` | Create/overwrite a file, or append when it already exists. |
| `patch` | Hashline anchored edits: `{path, pos, end, lines}` per change, many per call, `[]` deletes. |
| `glob` | Workspace file discovery (respects `.gitignore`). |
| `grep` | Regex content search with glob filters, backed by `grep-searcher`. |
| `bash` / `powershell` | Run commands in a pty; background mode returns a pid. Which one is chosen in `/settings` → **terminal** (Windows only). |
| `await` | Wait for a background process and return output/exit status; `input` types into its terminal first, byte for byte, so `\r` is Enter and `\u001b` is Esc. |
| `mission` | State the session goal (`goal`, `done`); unfinished goals trigger a chase. |
| `web_search` | Web search through the backend chosen in `/settings`. |
| `lsp` | Ten semantic operations backed by a real language server, with L0 fallback. |
| `mcp__server__tool` | Tools exposed by configured MCP servers. |

Remote `read` results are wrapped as untrusted external content so fetched pages
cannot impersonate instructions. HTML is parsed once with `html5ever`; the
boilerplate subtrees are pruned from that DOM and the same tree is handed to
`html2md`, so scripts, styles and `<head>` metadata never reach the Markdown and
every named entity is decoded.

`web_search` uses one backend at a time, chosen in `/settings` → **web search**:

| Backend | Credential | Notes |
| --- | --- | --- |
| `brave` | API key (required) | Brave Search API |
| `tavily` | API key (required) | Tavily `/search` |
| `searxng` | Instance URL (required) | Any instance with the JSON API enabled |
| `bing` | API key (optional) | Without a key Bing's RSS results are read (falling back to the HTML page); with one the official v7 API answers. `web_search` returns 10 results by default (1-10 configurable). |
| `duckduckgo` | none | HTML endpoint; it rate-limits scraping |

Keys live in `config.json` under `[search]` (`braveApiKey`, `tavilyApiKey`,
`bingApiKey`, `searxngUrl`). A file that says nothing falls back to
`BRAVE_API_KEY`, `TAVILY_API_KEY` and `SEARXNG_URL`, so an environment-only
setup keeps working. `bing` is the default because it needs no account; the
keyless request pins the `zh-CN` market because Bing's regionalised public page
otherwise returns unrelated local results.

On Windows installed with Git for Windows, `/settings` → **terminal** chooses
which shell `bash`/`powershell` spawns: the bash that ships with Git (unix
quoting and paths, no PowerShell syntax) or the native PowerShell (the default).
The row only exists where the choice does, and it writes `shell.prefer` as
`"git-bash"` or `"powershell"`. Switching applies immediately and stops the
background processes the previous shell started, since they die with it. The
bash is taken from the `git.exe` that is found, never from the first `bash.exe`
on PATH, so a WSL install cannot be mistaken for Git Bash.

### Anchored editing (Hashline)

`read` returns lines tagged as `line#anchor|content`. Line numbers choose the
position; the anchor is an xxHash32 of that line's normalized content, rendered
in the alphabet `ZPMQVRWSNKTXJBYH`, and only confirms the line is still the one
the model saw. `patch` takes a list of changes, each one range of one file:

```json
{
  "files": [
    { "path": "src/lib.rs", "pos": "12#VQ", "end": "14#SY", "lines": ["fn main() {}", "}"] },
    { "path": "src/lib.rs", "pos": "18#KZ", "end": "18#KZ", "lines": ["<line 18 as read>", "// new"] },
    { "path": "src/lib_test.rs", "pos": "3#MN", "end": "3#MN", "lines": [] }
  ],
  "dry_run": false
}
```

`pos` and `end` are the first and last line of the range, inclusive - they have
the same value for a one-line change. `lines` is the new content, one entry per
line; `[]` deletes the range. There is deliberately no `op`: one shape for every
change means a model cannot leave a field out and still be "complete". To insert
after a line, repeat that line as the first entry of `lines`, then add the new
line(s).

The same path may appear more than once, in any order, so a rename across
several places (or several files) is one call. Entries are sorted bottom-up
before application; the caller never has to reverse them. That call is one
decision: every change is validated against the file as it is on disk now,
before anything is written. A line that
moved because an insertion above it shifted the numbering is found again by its
still-present anchor. Identical lines share an anchor; when several copies exist
the nearest occurrence to the requested line wins, and only an exact tie is
rejected. A missing or tied anchor rejects the whole call with `E_STALE_ANCHOR`
and returns the current anchor table plus ready-to-use `line#anchor` suggestions
- the workspace is never left half-patched. Changes are applied bottom-up, so
their line numbers refer to the same snapshot and never need adjusting. If a
file changed on disk after it was read, the call aborts with
`E_STALE_SNAPSHOT` rather than clobbering it. The result returns fresh anchors
for the touched range, a unified diff and language-server diagnostics per file.
`write` into an existing file appends without destroying content; the append
result message is exactly `文件已存在，内容已追加`.

Anchor width defaults to 2 characters and can be raised to 4 with
`edit.anchorWidth`.

## Language servers

The `lsp` tool supports `definition`, `type_definition`, `implementation`,
`references`, `hover`, `document_symbols`, `workspace_symbols`,
`call_hierarchy`, `rename`, and `diagnostics`. Servers are spawned lazily,
restarted a bounded number of times, and shut down when idle.

Two extra ops let the agent manage the server itself, taking `server` (the id)
instead of `path`:

| Op | Effect |
| --- | --- |
| `install` | download the newest release; the consent card is shown and the call waits for the answer (120s), then fails with `E_LSP_CONSENT_DECLINED` if refused |
| `restart` | stop the server, start it again and wait until it is ready |

Both are refused when `lsp.enabled` is false, and `install` reports an unknown
id together with the ids the registry does have.

When a server is missing and `lsp.autoDownload` is enabled (the default), the
harness installs the newest release. The version is resolved from the
`github.com/<owner>/<repo>/releases/latest` redirect - a plain HTTPS request
that costs no API quota - and the artifact is fetched with a direct `GET` of
`.../releases/download/<tag>/<asset>`. Nothing is pinned in the registry, so a
release every week never leaves a stale URL behind.

Downloads are not checksum-verified. Trust comes from explicit consent, HTTPS
only, a host whitelist, a 256 MiB archive cap and extraction checks that reject
paths escaping the target directory.

Shortly after startup the harness asks each *installed* server's release page
for its newest tag and emits `update_available` when it differs from the cached
copy; nothing is downloaded automatically. `lsp update <server>` installs the
newest release and keeps a single version per server in the cache.

Transport rules are enforced for every download:

- HTTPS only, with redirects re-checked against a host whitelist;
- the archive is at most 256 MiB, enforced while it streams in;
- connecting times out after 15s and a stalled transfer after 60s;
- the body is streamed, so the status line shows `lsp clangd 42% 12.3/29.4 MB`
  and `lsp install` prints a line at least every few seconds while it runs;
- the user consents interactively, or `lsp.allowDownloadsNoninteractive` /
  `--yes` is set.

```sh
rustedharness lsp list                    # registry + installed versions
rustedharness lsp install rust-analyzer   # newest release, cached locally
rustedharness lsp update rust-analyzer    # re-install the newest release
```

The TUI exposes the same verbs under one command, so nothing LSP-related is a
top-level slash command:

| Command | Effect |
| --- | --- |
| `/lsp` | status panel: language, installed version, state |
| `/lsp install <id>` | download the newest release |
| `/lsp update <id>` | re-install from the newest release |

Typing a space after `install` or `update` completes server ids from the
registry and marks each one installed, downloadable, or manual. On the CLI
every subcommand validates the id against the same registry, so a typo prints
the valid list.

The status line carries the live state: `lsp rust` while a server is up,
`lsp rust warm` while it is still loading the workspace, `lsp c down` when it
failed to start, and `+N` for the servers behind it. `/lsp` shows the full list
with ids and versions.

Without a server, L0 provides definitions, references, and identifier lookup
from a real tree-sitter parse indexed in SQLite (stored per workspace under
`.rustedharness/`). All 17 bundled grammars are
available: Rust, C, C++, Go, TypeScript, TSX, JavaScript, Python, Java, Kotlin,
C#, Ruby, PHP, Swift, Scala, Lua, and Elixir. L0 answers are labelled
name-based and lower confidence than LSP results.

## Web UI and API

`rustedharness-web` binds to `127.0.0.1:8787` by default. Set `--token` (or
`web.auth_token`) to require `Authorization: Bearer …`; the WebSocket accepts
the token as a query parameter because browsers cannot set headers on a
WebSocket handshake.

| Endpoint | Description |
| --- | --- |
| `GET /` | Embedded single-page UI |
| `GET /api/health` | Unauthenticated health probe |
| `GET /api/config` | Redacted runtime configuration and resolved model catalog |
| `GET /api/sessions` | Saved session summaries |
| `GET /api/sessions/{id}` | Full transcript |
| `DELETE /api/sessions/{id}` | Delete a saved session |
| `GET /api/tree?session=…&path=…` | Lazy directory listing for the session workspace |
| `GET /api/file?session=…&path=…` | Read-only text payload (256 KiB cap) |
| `GET /api/dirs?path=…` | Directories only, absolute paths: the folder picker |
| `GET /assets/xterm.js` | Vendored `@xterm/xterm` (see `crates/web/assets/README.md`) |
| `GET /ws` | Bidirectional event/command stream |

Each WebSocket connection gets its own `Agent`; closing the tab cancels the
turn and shuts the agent down. Anything the TUI can change, the browser changes
over the same socket: `describe_settings` returns the whole editable surface
(session, general, compaction, web search) as data with the current value, the
allowed options and a control kind, and `set_setting` writes one key through the
same `Agent` setter the TUI uses, so the two frontends cannot drift. The model
picker and its add-model wizard (`describe_models`, `discover_models`,
`add_model`, `set_compact_model`), rollback (`rollback`, which answers with a
fresh snapshot so the feed can be rebuilt), language-server installs
(`describe_lsp`, `install_lsp`) and the terminal (`open_terminal`,
`terminal_input`, `terminal_resize`, `close_terminal`) are socket commands too,
because only the connection owns the agent. The UI is a three-column workspace:
a collapsible session/file tree, the chat stream with a mission dock and composer,
and an inspector for code, Markdown/JSON preview, LSP/process activity, or an
interactive shell in the workspace.

The browser has controls and no commands: the model is a dropdown in the
composer's bottom-right corner, the working directory is the folder button next
to it, a message's context menu rolls back to it or copies it, the LSP status
line opens a server manager with download and update buttons, and the keyboard
button in the header lists what the page's keys do. A line starting with `/` is
prose and goes to the model - there is nothing to parse it as a command any
more.

Every setting row sends the value of the option that was clicked, and that value
is text - `"30"` for the retry count, `"git-bash"` for the shell, never the
label the row renders. The server parses it, so a row cannot be added to the UI
that the server then rejects.

The folder picker is one dialog, drawn by the page. Driving zenity, kdialog,
osascript or the PowerShell shell from the server produced a different window on
every platform, needed a desktop on the machine running the server, and broke
entirely when the browser was on another host.

The file tree carries `git status` per entry - modified yellow, untracked and
added green, deleted and conflicted red, renamed purple, ignored dim - with a
directory inheriting the strongest status below it and a one-letter mark on the
right. The TUI's file browser reads the same `git::statuses` and shows the same
mark. Neither hides anything: dotfiles and `target/` are entries like any other,
which costs nothing because a directory is read only when it is expanded.

The transcript is virtualized: only the messages around the viewport exist in
the DOM, each item keeps its measured height so the scrollbar stays honest for
the parts that were never rendered, and the height of a kind already measured
turns into a bytes-per-pixel estimate for the rest. A 1600-message session
mounts about eleven nodes. `overflow-anchor` is off because the list owns its
scroll position.

The prefix sums of those heights live between syncs in one buffer that grows and
never shrinks, and a sync only rebuilds them when an item's height actually
changed - and then only from that item on, which makes one growing message at
the end of the feed a constant-time relayout. A scroll event that changed
nothing is a walk over the mounted nodes plus a binary search. Measured per
wheel notch in Chromium, 1600x900: 3.26 ms -> 1.25 ms for 2 000 messages and
5.76 ms -> 1.35 ms for 20 000, where a rebuild of the sums alone used to cost
2.9 ms.

The terminal is a real pty in the workspace directory, rendered by xterm.js with
the bytes going straight from the pty to the emulator. That is what buys
scrollback, 256/true colour, mouse reporting and full-screen programs; a
server-side emulator can replay a screen but cannot hand back the history a user
scrolls through. Output is base64 because a chunk can end mid-UTF-8, one read is
one frame, and the pty dies with the connection. xterm.js is vendored
(`crates/web/assets/`) so the page works offline.

A terminal has an id, and its frames carry it: restarting the shell must not
paint the old shell's last bytes into the new screen. Its two threads keep the
reactor out of the pty - keys are queued to a writer thread instead of blocking
the connection on a child that stopped reading, and the frame queue is bounded,
so a tab that stops reading stalls the shell exactly like a real terminal
instead of growing memory here (measured: 150 KB of growth for four seconds of
`yes` into a paused socket).

It streams text and reasoning, renders tool cards and consent prompts, offers
dark/light themes, and uses the real `HarnessEvent` protocol without demo data.
Reasoning cards stay expanded while thinking streams and fold automatically once
the message completes. Tool cards stay open while running, show sanitized live
screen updates from `bash` commands (throttled 16 KiB tails), then fold when the
result arrives.
The same page is responsive: the right inspector becomes an off-canvas drawer
below 1180 px, the workspace tree below 900 px, and phone layouts use
safe-area padding, bottom-sheet modals, and 16 px composer text to avoid iOS
zoom. HTML/SVG files are never executed in the preview.

The tree and file endpoints resolve paths through `WorkspacePathResolver`;
they reject traversal and symlinks, cap listings at 500 entries, and return
binary/oversized files without rendering.

The Tauri GUI starts the same server on loopback and points a native window at
it, so the desktop and browser experiences stay identical - every feature above
is the same code. It prefers a fixed port (7317) because `localStorage` is keyed
by origin: an ephemeral port would forget the theme, the panel widths and the
token on every launch. A second instance falls back to an ephemeral port. It
ships one image - a rusted saddle, the project's namesake - as the window and
bundle icon and as the executable icon of all three binaries
(`crates/gui/icons/`); the browser build serves the same artwork as its
favicon.

## MCP

MCP servers are loaded from `mcp.json` in the workspace, then the config
directory, unless `mcp.configPath` points elsewhere. Stdio and Streamable HTTP
transports are supported through the official `rmcp` client. Exposed tools are
namespaced as `mcp__server__tool`;
`mcp.deny` removes specific tools or whole servers. MCP tool calls are subject
to the same workspace anchoring and timeouts as built-in tools.

## Security notes

- The workspace boundary is enforced on every filesystem tool, including
  symlink resolution; `..` traversal is rejected. The one exception is the
  system temp directory, which holds the spilled tool-output logs the model is
  told to read and is granted explicitly for that reason.
- The web server binds to loopback by default. If exposed, use a token and a
  TLS-terminating proxy.
- LSP downloads require explicit consent and are restricted to HTTPS on
  whitelisted hosts. They are not checksum-verified; run the harness in a
  container or VM if the download source is not trusted.
- Fetched web content is clearly marked untrusted and truncated.
- Shell commands run with the user's privileges. The harness is not a sandbox;
  run it in a container or VM if you need isolation.

## Development

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo bench --workspace
cargo build --workspace
```

`cargo bench` runs the resume, syntax-highlighting and live-LSP probes. The LSP
probe requires `rust-analyzer` on PATH and skips cleanly when it is absent.

A live check against any OpenAI-compatible server is
`python3 script/live-tool-test.py --base-url http://127.0.0.1:8080/v1 --model …`
(needs `--jinja` on llama.cpp for tool calls): thirteen natural-language tasks
that assert the model really called the tool, with the result fed back.

Every tool has its own test too: `python3 script/tool-test.py` sends one real
`call {"name": ..., "arguments": ...}` per case through the agent (111 cases:
arguments, error codes, side effects on disk, and what the provider actually
received) against a stub model and a stub search backend. `docs/tool-testing.md`
is the matrix, the error-code table and the list of what needs a real language
server or a real key.

The web front end has a browser test of its own: `python3 script/web-ui-test.py`
starts a stub provider and two servers, drives Chromium through every control
(113 checks, ~80 s) and asserts what the server actually received. It needs no
API key; `docs/web-ui-testing.md` explains what each check means, what a failure
looks like, and what the suite cannot cover.

CI runs formatting, clippy with warnings denied, tests, and builds on Linux,
macOS, and Windows. The GUI is built in its default configuration, which does
not require webview libraries; building `--features desktop` additionally needs
the platform webview stack
(WebKitGTK on Linux, WebView2 on Windows, WKWebView on macOS).

### Build cache

A clean `cargo test --workspace` leaves 2.9 GB in `target/`. Three settings keep
it there instead of letting it grow into the tens of gigabytes:

- `[profile.dev]` disables incremental compilation. Its per-crate session cache
  is the largest single consumer (14 GB in one measured `target/`) and only pays
  for itself inside a long edit/compile loop: a one-file edit of the core crate
  takes 10 s with a warm session against 35 s without, while a from-scratch
  build is 85 s against 35 s. Use `CARGO_INCREMENTAL=1 cargo test -p <crate>`
  for such a loop.
- `debug = "line-tables-only"` keeps `file:line` in backtraces without full
  DWARF, which is what makes debug symbols the larger half of a build.
- CI sets `CARGO_INCREMENTAL=0` and `CARGO_PROFILE_DEV_DEBUG=0`: no CI run reuses
  a compiler session, and debug info is most of a build's size.

Each distinct feature set, `RUSTFLAGS` value or dependency version gives a crate
a new artifact hash, and cargo never deletes the previous copy - a dependency
bump re-hashes every crate above it. So experiment flags belong in their own
`CARGO_TARGET_DIR`, and a `target/` that has seen months of dependency changes
is worth one pass of `script/prune-target.py` (report only; add `--apply` to
delete superseded artifacts that are also untouched for `--days` 7).

The build cache must not live on a tmpfs, and a `target/` directory should never
be copied with `cp -r`: both fill the RAM-backed temp directory that a `target/`
of this size overflows.

## Deliberate choices

These are documented substitutions or additions that keep the build portable
and the trust model explicit:

- **Language-server downloads** are consented, HTTPS-only and host-whitelisted,
  but not checksum-verified.
- **GUI** is an optional `desktop` feature rather than a default build target.

## License

MIT. See `LICENSE`.

`html2md` (used for `read(URL)` HTML conversion) is **GPL-3.0+**. Building and
distributing a binary that links it means the combined distribution must comply
with GPL-3.0; the project's own source remains MIT. If a fully permissive build
is required, replace `html_to_markdown` in `crates/core/src/web.rs` with a
converter that has compatible licensing.

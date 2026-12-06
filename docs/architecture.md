# Architecture

RustedHarness is a workspace of five crates. `rustedharness-core` owns all
state and behavior; the four binaries are thin adapters over the same event
protocol.

```
                 ┌──────────────────────────────────────────┐
                 │           rustedharness-core            │
                 │                                          │
  OpenAI-compatible  ──▶  Provider ──▶ Agent loop ──▶ Tools │
                 │             │            │        │      │
                 │        UsageTracker  Compactor  LSP/MCP │
                 │             │            │        │      │
                 │         SessionStore   CodeIndex    Pty   │
                 └───────────────┬──────────────────────────┘
                                 │ HarnessEvent / HarnessCommand
          ┌──────────────────────┼───────────────────────┐
          │                      │                       │
   rustedharness          rustedharness-web
   (TUI/CLI: run/tui/...) (axum + WebSocket)
          │
   rustedharness-gui
   (Tauri, optional)
```

## Core

`agent.rs` implements the turn loop:

1. Build the minimal system prompt with cross-tool policy; tool-specific
   details stay in each tool description.
2. Stream a Chat Completions request, forwarding deltas and reasoning through
   an unbounded channel.
3. Append the assistant message; execute each tool call through the registry
   (MCP tools are included dynamically).
4. Append tool results and repeat until the model stops, the turn limit is
   reached, compaction requires a summary, or cancellation fires.
5. Optionally chase an unfinished mission, then persist every message as a
   JSONL session record.

Rate-limited (429) requests retry at a fixed three-second interval
(`RATE_LIMIT_RETRY_INTERVAL`) for up to `agent.rateLimitRetries` attempts;
quota exhaustion is terminal.

Provider requests have **no timeout by default** (`agent.httpIdleTimeoutMs`
is `0`): a slow free API may take as long as it needs. Every wait — response
headers, each streamed chunk, and the non-streaming `complete` used for
summaries and URL extraction — is raced against the turn's cancellation token,
so Esc/Ctrl+C ends it immediately; `complete` takes the caller's token for
exactly that reason. Setting `httpIdleTimeoutMs` adds an idle budget in
milliseconds: the request is abandoned once that long passes without a single
byte, which is the only case where the harness gives up on a stalled provider.

Cache accounting lives in `cache.rs`. Providers report cached prompt tokens in
`usage`, but not why an entry was lost, and none of them publishes a cache
lifetime, so `CacheWatch` compares each turn with the previous one: prompt
tokens that were already cached but billed again are a miss. Misses above ~20k
tokens are announced once, with the facts that were observed — the missed
tokens, the gap since the previous request, and whether the model changed.
Nothing claims a lifetime, because there is no API to ask for one. Compaction
resets the comparison because it rewrites the prompt on purpose.
`agent.showCacheMissNotices` (default on) silences the notices.

The loop holds no borrows across `.await`: shared state is behind `Arc` and
snapshotted or cloned at await boundaries. Each tool call receives a
`ToolContext` with the workspace resolver, config, provider, LSP hub, web
client, code index, and process registry.

### Tool batches

One assistant message may carry several calls; they are one decision and the
model usually writes them together (`read` two files, then `grep`). All of them
are decoded and announced first (`ToolCall` events in request order, so a card
appears as soon as the batch arrives), then `ToolRegistry::run_batch` runs them.

`Tool::concurrent(&args)` answers whether a call may run beside its neighbour.
Only reads say yes: `read`, `grep`, `glob`, `web_search`, and the read-only
`lsp` ops (`rename` with `apply: true`, `install` and `restart` say no). Anything
that can change the workspace says no — and is therefore a **barrier**: it runs
alone and splits the batch, so `[read a, patch a, read a]` stays three groups and
the second read still sees the patch. Unknown tools (MCP) and unusable arguments
share freely; they touch nothing. Grouping is `ToolRegistry::plan`, a pure
function, so the decision table is unit-tested without running anything.

`await` is decided per call: waiting is a read of another process's screen, so
two waits belong in one group and share it with reads, while `input` (keystrokes
into that terminal) may make the program change the workspace and is a barrier.
An empty `input` types nothing and counts as a wait.

Within a group the futures are joined on this task (no `spawn`, so tools keep
borrowing `&ToolContext`). Results are then emitted in request order, so the
transcript and the event stream keep the model's order. Two 400 ms fetches in one
message finish in ~400 ms; the test asserts it stays under 700 ms, and running
them serially turns it red. The same holds for two `await`s on two background
processes (`two_awaits_wait_side_by_side`). Cancellation is checked between
groups: calls that never started are reported as `E_CANCELLED` results so their
cards resolve, and the transcript is left alone — a cancelled turn does not
continue.

### Configuration

`config.rs` merges `~/.rustedharness/config.json` (settings and model choice)
with `~/.rustedharness/models.json` (Pi-style providers and model lists), using
`jsonc-parser` so comments and trailing commas keep accurate error locations. The
directory can be moved with `RUSTEDHARNESS_DIR`. There is no built-in provider
or default model: an unset choice falls back to the first configured model, so
a bare `models.json` is usable immediately; with no models at all it displays
as `None`, and headless runs fail before the first turn. Model
references are `provider/model` or a bare unique id, and each model carries its
own optional context window and output cap. API keys and header values support
literals, `$ENV`/`${ENV}` interpolation (`shellexpand`, with unset variables
expanding to nothing), and `!command`.

### Provider compatibility

`provider.rs` emits OpenAI Chat Completions bodies and parses BYOT SSE chunks.
`responses.rs` implements the OpenAI Responses API (`"api":
"openai-responses"`), translating the internal transcript into `input` items,
`instructions` and flat function tools, and folding `response.*` SSE events
back into the same `Completion` through `async-openai`'s BYOT Responses client. A `Router` selects the provider that owns each
request's model, so the agent and compaction models can use different endpoints
and different protocols in one session. `Compat` resolves Pi's defaults from
the endpoint: `max_tokens` vs `max_completion_tokens`, `system` vs `developer`,
streaming usage,
`finish_reason`, `store`, tool-result names, assistant content, and DeepSeek's
empty `reasoning_content`. Normal agent requests carry `agent.thinking`
(default `medium`) as `reasoning_effort`, but only for a model that declares
`reasoning`; a non-reasoning model never receives the field. `reasoning_content`
is replayed automatically when present; `tool_choice`/`parallel_tool_calls` are
left to request options, so
the default request omits them. The provider never retries a rejected request
with fields removed.

Advanced Pi compat fields that require thinking levels, strict/grammar tools,
cache markers, routing, or Anthropic message blocks are not implemented:
`thinkingFormat`, `chatTemplate*`, `openRouterRouting`, `vercelGatewayRouting`,
`zaiToolStream`, `cacheControlFormat`, `promptCacheKeyMode`, session-affinity
headers, `thinkingTokenBudget*`, `supportsStrictMode`,
`supportsOpenAIGrammarTools`, and mid-conversation tool/system flags. They are
ignored, not guessed, so a request never contains a field the endpoint did not
opt into through a supported switch.

### Path anchoring

`paths.rs` resolves every tool path against the session workspace:

- relative paths are joined to the workspace root;
- `..` segments are normalized before the check;
- symlinks are canonicalized before the check;
- existing and new paths are handled separately, so a file can be created
  inside the workspace but not outside it;
- absolute paths inside the workspace are accepted.

The system temp directory is granted as an extra root
(`WorkspacePathResolver::with_extra_root`) because `spill.rs` writes long tool
output there; nothing else outside the workspace is reachable.

This is the only tool-level policy: all tools are auto-allowed otherwise.

### Spilled tool output

Tools declare whether a long result is a log or a value
(`Tool::spills_long_output`). The shell, `await`, `lsp` and `web_search` say
yes: their output is searched, not read, and cutting it loses the end - the
failure line of a build, the last diagnostic of a file. For those, a result
above `spill::MAX_INLINE_BYTES` (128 KiB) never enters the conversation: the
full text is written to `<temp>/rustedharness-logs/<millis>-<tool>-<call id>.log`
and the tool message becomes a notice naming that file, which the model then
`grep`s and `read`s. Logs older than a day are pruned when a new one is written,
and a failed write falls back to the head of the output plus the error so the
model is never left believing a tool returned nothing.

Everything else - `read` above all, but also `grep`, `glob` and MCP tools - is
truncated at 256k characters by `truncate_tool_output`. There the result is the
answer the model asked for, and a pointer to a copy of the file it just asked
for would only cost it a second request.

### Images

`imaging.rs` decides what `read` does with an image. It sniffs the format with
the `image` crate (png, jpeg, gif, webp, bmp, ico), passes the file
through untouched when its longest edge already fits `image.maxEdge` and the
format is one providers accept, and otherwise scales it once to that edge with
the aspect ratio kept: JPEG stays JPEG (quality 85, alpha flattened onto
white), everything else becomes PNG. The limit is a pixel count and not a byte
count because pixels are what the provider charges for and what makes text
legible; a 1568 px image is comfortably inside every provider's byte cap in
either format. The tool result carries the caption and the bytes stay in
`ToolOutput::images`, so they never touch the event stream.
The agent loop attaches them as a user message *after* the batch of tool
results, because providers only accept images from the user role and a user
message between two tool results would break call/result pairing. The message
text starts with `session::IMAGE_NOTE_PREFIX`; `is_user_message` and
`is_image_note` both use it to keep the attachment out of `/rollback`'s list of
user turns.

### Project instructions

`config::instructions_from` reads exactly two files: `<workspace>/AGENTS.md`,
and `~/.rustedharness/AGENTS.md` as the fallback. The workspace file wins
outright - no merging, no walking up parent directories - and an empty file
counts as absent. The text is appended to the system prompt under a heading
that names the file, so the model knows which rules it is following; the prompt
is rebuilt by `refresh_system`, which runs on start, config reload and cwd
change.

### Hashline editing

`hashline.rs` hashes each line's normalized content with xxHash32, ignoring
neighbouring lines, and encodes the hash in a short alphabet. `read` emits
`line#anchor|content`; the line number is authoritative and the anchor only
confirms that the line still has the content the model saw. Identical lines
therefore share an anchor; collisions are accepted because the hash is a guard,
not an identity. `patch` validates anchors against one snapshot, sorts same-file
changes bottom-up regardless of input order, rejects overlapping ranges, and
writes nothing unless the whole batch is valid. If the requested line no longer
holds the anchored content but that anchor occurs elsewhere, the range is
translated to the new line number (line drift from an insertion); with several
identical copies the nearest candidate wins, and only an equally close tie stays
a stale-anchor error because choosing one would be a guess. The file is re-read
before writing to detect external changes. `write` appends to existing files
instead of truncating.

A call carries `files: [{path, pos, end, lines}]` - one entry per change, and
the same path may repeat - so a refactor across files and a rename across
several places are the same call and the same decision: `prepare_files` groups
the entries by path, reads and validates every file into `PreparedFile` values
without touching the disk, all snapshots are re-checked after that, and only
then is anything written. A stale anchor in the last file therefore leaves the
first file untouched.

There is one shape and no `op` field on purpose. Every earlier variant with
optional content fields let a grammar-constrained model end the call as soon as
the required field was filled: `edit` had `required: ["op"]`, so a model could
emit `{"op":"replace_text","pos":"2#TK"}` and stop, having dropped `newText`,
and `pos` was invented whenever `op` did not need one. Measurements against
small and hosted models (see `docs/tool-testing.md` §12) settled the current
form: `pos`, `end` and `lines` are required, so there is no cheapest branch, and
`lines: []` is the only way to say "delete".

### Token accounting

`token.rs` records only the `usage` object returned by the provider. It keeps
the latest prompt/completion/total counts for the status UI, the latest context
size for compaction, and cumulative totals. There is no local tokenizer,
heuristic, or calibration factor. If a gateway omits `usage`, the agent emits
one warning and leaves the last known numbers untouched rather than fabricating
values.

### Compaction

`compact.rs` fires when the latest provider-reported context size reaches
`compactThreshold` of the resolved context window (using `total_tokens`, or
prompt plus completion when a gateway omits the total). A model without a
declared window falls back to `config.json`'s `contextWindow`, then to 128000,
so an incomplete model catalog does not disable compaction. It keeps the system prompt and the
last `keepRecentTurns` turns and records the summary in a five-section form.
Orphaned tool results are pruned with their assistant tool calls. After a
successful compaction the context counter is reset, so stale pre-summary
numbers cannot retrigger compaction.

`compactModel` is optional. With no separate model (the default, shown as
`None` in `/settings`), the summary call reuses the agent model's live system
prompt, tool catalog and old messages, appending only the summary instruction:
the provider sees the same prefix and can serve it from prompt cache. A
separate summary model starts cold. `compactStripContext` enables trimming:
`sendRecentTurns` recent user turns of the summarised transcript are sent in
full, while older turns lose the content selected by `stripContent` (`none`,
`toolOutput`, or
`toolOutputAndThinking`). `keepRecentTurns` independently controls how many
turns are kept verbatim after compaction. `compactThinking` sets the reasoning
effort of the summary request for both paths: `off` omits the field, otherwise
the level is sent as `reasoning_effort` on Chat Completions and as
`reasoning.effort` on Responses, but only when the compaction model declares
`reasoning` and the provider's compat allows reasoning effort. `/settings`
exposes the model, thinking, threshold, both turn counts and the strip
controls. Auto-compaction is always
on, and each change applies to the running agent and is persisted under
`agent` in `config.json`. While the model is `None` or
`compactStripContext` is off, the dependent trim controls are disabled.

### Adding models at runtime

`/model` lists the configured models and ends with an "Add model..." row that
opens a full-screen form (`AddModelState` in `tui/src/app.rs`): base URL, API
key, then the models the endpoint advertises. The list comes from
`discovery.rs`, which asks `GET {base}/models` and accepts the envelopes and
field names seen in the wild (`data`/`models`, `context_length`/
`context_window`/`max_model_len`/OpenRouter's nested `top_provider`), leaving
anything it does not recognise unknown instead of guessing. The request runs on
a worker task and comes back as `OpResult::Catalog`, so the UI never blocks on
the network; a reply whose URL no longer matches the open wizard is dropped.

`Config::add_model` edits `models.json` as JSON rather than regenerating it, so
hand-written keys and comments-adjacent structure survive; the provider id is
derived from the endpoint host and an unknown context window writes no key at
all. `Agent::add_model` then reloads `config.json`/`models.json`, rebuilds the
router and swaps the `ToolContext`'s config and backend, so the model the wizard
just saved is usable in the running session.

### Sessions

`session.rs` writes pi's v3 session format, one JSON object per entry, to
`<dir>/--<encoded cwd>--/<timestamp>_<id>.jsonl`. The directory and file naming,
the header, the entry ids and `parentId` chaining, and every entry type are pi's,
so `session.dir` can point at `~/.pi/agent/sessions` and both tools read and
append the same files. Writes are append-only; a torn final line is ignored on
load. Lookup scans the session directory and accepts an id or a unique prefix,
including for pi file names where the id follows the last `_`.

Two kinds of noise are filtered rather than carried forward. On load, a message
whose content is empty is dropped (pi stores every failed API call as an
assistant message with `stopReason: "error"` and no content), as is a user line
that is a frontend command (`/model x`, `/view ...`); roles we do not model
(`bashExecution`, `custom`, future ones) are converted like pi converts them or
skipped, never treated as a torn line. On write, the same two shapes are never
produced, and the model is kept as a single `custom` snapshot entry that is
rewritten in place instead of a `model_change` trail.

The transcript file is created lazily with the first user message, so launching
and quitting leaves no artifact behind; compaction records are replayed with
pi's exact summary wording so a resumed transcript matches the compacted view.
`LoadedSession::path` carries the resolved file, which is what `Agent::resume`
appends to.

`/rollback` cuts a session back to one of its user inputs. `SessionWriter` does
it by rewriting the file in place (temp file + rename, so a crash cannot leave
half a session behind) up to and including the chosen `message` entry with
`role: "user"`, then re-deriving `last_id` and `message_ids` from what is left,
so the next entry chains onto the retained turn. The agent then reloads the file
and replaces its messages, usage and mission from it: the file is the transcript of
record, which keeps memory and disk in step. Unlike pi's `/tree` there is no
branch — the discarded turns are gone, and the flow asks for a second
confirmation before deleting anything.

### Code intelligence

`lsp.rs` speaks JSON-RPC over stdio to one server per language, with document
sync, bounded restarts, idle shutdown, and ten operations. Result types come
from `lsp-types`, and `line-index` converts between UTF-16 (LSP) and byte
offsets. `intel.rs` maintains the L0
index in SQLite using real tree-sitter parses, with 17 bundled grammars. The
database lives in `<workspace>/.rustedharness/index.sqlite`: the index describes
one workspace, so it is created, invalidated and deleted with it, and a
`.gitignore` inside that directory keeps it out of version control. A workspace
that cannot be written to falls back to an in-memory database.
(Rust, C, C++, Go, TypeScript, TSX, JavaScript, Python, Java, Kotlin, C#, Ruby,
PHP, Swift, Scala, Lua, Elixir). Definitions come from language-specific AST
node kinds and references from identifier leaves, so comments, strings, and
keywords are not mistaken for symbols. L0 is used while a server warms up or
when none is installed. `lsp_tool.rs` exposes both through a single `lsp` tool
and labels L0 answers as name-based.

`LspHub::diagnostics_for` answers with three states, not an `Option<String>`:
`Unavailable` (LSP disabled, or nothing installed for that language), `Clean`,
and `Errors`. `append_diagnostics` prints nothing at all for `Unavailable` -
a "no diagnostics" line without a server behind it reads as "this file was
checked and is fine", which is exactly the false report a write result must not
make. `Clean` keeps that line because a server really did look.

A server binary is found through `which` (PATH with `PATHEXT` on Windows) or
the per-language/id `lsp.servers` override before the cache is consulted.

Language servers are installed from their GitHub releases after consent. The
registry stores no version: `ServerSpec::repo` names the project and
`ServerSpec::asset` is the file name template, so `latest_tag` reads the tag out
of the `releases/latest` redirect (a plain HTTPS request, no API quota) and
`download_target` builds `.../releases/download/<tag>/<asset>`. The asset
template carries `{tag}`, `{target}`, `{os}` and `{ext}`, because GitHub assets
embed the tag and change extension per OS; the archive format is inferred from
the resolved file name. A pinned `lsp.downloads.<server>.version` skips the
redirect, and `.url` replaces the URL entirely, which is what keeps installs
working when github.com is unreachable.

`download_manifest` validates the resolved URL against the HTTPS and
official-host rules, then streams the artifact into the cache. Downloads are
not checksum-verified: trust comes from explicit consent, the host whitelist,
the 256 MiB cap and extraction checks that reject paths escaping the target
directory.

`LspHub::new` schedules `check_updates`, which compares each installed version
with `latest_tag` and emits `update_available` when they differ. Installs write
`lsp/<server>/<tag>/` and `prune_other_versions` deletes the directory they
replaced, so `installed` always describes a single copy.

### Web search

`web_search` runs exactly one backend, picked in `/settings` → web search and
stored under `[search]` in `config.json` (`SearchConfig`). Each backend has its
own payload parser as a pure function (`parse_brave`, `parse_tavily`,
`parse_searxng`, `parse_bing_api`, `parse_bing_rss`, `parse_bing_html`,
`parse_duckduckgo_html`)
so the shapes are tested without a network. Brave, Tavily and SearXNG are
JSON APIs; Bing reads its RSS page until an API key upgrades it to the official
v7 endpoint; DuckDuckGo scrapes `html.duckduckgo.com`, unwrapping its
`/l/?uddg=` redirects. A backend that cannot answer says which credential it
needs instead of silently returning nothing, and `SearchConfig::credential`
falls back to the documented environment variables when the file is empty.

A backend declares its credential exactly once, in
`SearchBackend::credential() -> Option<Credential { key, kind }>`: the `[search]`
key that stores the value and whether it is a required key, an optional key, or
an instance URL. The settings panel, the save path and the "is it usable" check
all read that one table.

### Web fetching

`web.rs` fetches a page, decides whether the body is HTML, and converts it for
the model. HTML is parsed once with `html5ever`; the boilerplate subtrees
(`script`, `style`, `noscript`, `svg`, `head`, `iframe`, `template`) are pruned
from that DOM, and the same tree is walked by `html2md` to produce Markdown, so
nothing is serialized and re-parsed on the way. Titles come from the `<title>`
element's text, which the parser has already entity-decoded, and search-result
titles and snippets are reduced to text with the same walk. Entity decoding uses
`html-escape`, so every named reference is understood rather than a fixed list.
Bodies over `MAX_BODY_BYTES` are rejected before parsing and the Markdown is
truncated to `MAX_MARKDOWN_CHARS`.

A `read` with an `http(s)` path is one fetched resource, not a window over a
file: `offset`/`limit`/`raw`/`max_bytes` are rejected with `E_INVALID_ARGUMENT`
rather than silently ignored. Without `prompt` the tool returns the cached
Markdown; with `prompt` the request is answered by the **compaction model**
(`WebReadRequest::compact_model`, which is the main model when `compactModel` is
empty) in a separate, non-streaming, temperature-0 call with the page wrapped as
untrusted. That call shares no prefix with the conversation, so it never hits
the prompt cache; configuring a small compaction model makes page extraction
cheap as well. Results stay in an in-process cache for `CACHE_TTL_SECS`, keyed
by URL and prompt.

### Processes

`proc.rs` spawns commands in a pty for foreground or background execution,
captures raw bytes, feeds them to `vt100` for progress bars/clear-screen output,
strips ANSI, and tracks child status.
Foreground runs can also publish throttled, byte-bounded screen tails as
`tool_output` events keyed by tool-call id; the final `tool_result` remains
authoritative. Background processes are addressable by pid through `await`;
their process groups are killed on timeout.

The pty's input side is shared state (`PtyWriter`) because two writers need it:
the reader thread answering ConPTY's cursor-position query, and `await.input`,
which types a tool's bytes into a live process. Nothing parses key names - the
bytes go into the terminal exactly as a keyboard would send them, so `\r` is
Enter, `\u{1b}` is Esc and an arrow key is its escape sequence. A finished
process refuses input (`E_PROCESS_EXITED`) rather than swallowing it, and the
write happens on the tool's task, which is bounded by the pty buffer (64 KB);
keys are far smaller than that, and a process that stopped reading can always
be killed.

### Mission

`mission` is the whole of the chase state: a goal in one sentence and whether it
is reached. It replaced a task list because a list cost the model a schema to
fill in and every step to keep accurate, while the chase only ever needed to
know whether the goal was met. `MissionStore::chase_message` returns a user-role
reminder while a goal is stated and not done; the agent injects it at most
`agent.chaseLimit` times per stall, then stops with `stop_reason:
"mission_incomplete"`. It is persisted as a `custom` entry
(`rustedharness.mission`) so a resumed session keeps nagging about the same goal.


## Frontends

All frontends translate their input into `HarnessCommand` and render
`HarnessEvent`. The CLI streams human-readable cards or JSONL. The TUI renders
a scrollback, input editor, mission/LSP/process panels, and a consent modal. The
web crate keeps one `Agent` per WebSocket connection; each connection gets a
snapshot on attach and the session is shut down on disconnect. The GUI starts
the same web server on an ephemeral loopback port and opens a Tauri window at
that URL.

The TUI writes cells; the terminal decides which font draws them. Two things
follow. First, every glyph the layout measures must be a glyph the terminal
agrees with, which is why ambiguous-width characters are folded to ASCII when
the console renders them double (measured once at startup, `RH_AMBIWIDTH`
overrides) and why nothing decorative is assumed to exist. Second, a console
whose font has no box-drawing or braille glyphs cannot be repaired from inside
the process: `tui.glyphs = ascii` draws the frame with `+ - |`, uses `-` for
rules, and folds the rest - box drawing becomes `+ - |`, block elements become
`#` - and `/settings` applies it live. The fold has one table (`narrow`), which
is also what the footer uses for the `¥` it draws straight into the buffer. Paste is the same
kind of boundary: the app enables bracketed paste so crossterm can report one
`Event::Paste`, and because mouse capture stops the console from ever seeing a
right click, the application reads the clipboard itself for `ctrl+v` and for a
right-button press.

## Testing

Unit tests live beside the modules. They cover path escapes (including
symlinks), anchor stability/staleness, batch atomicity, CRLF preservation,
provider compatibility switches, usage-only accounting, compaction, session
recovery, terminal emulation, LSP position conversion, tree-sitter extraction
across all bundled grammars, download URL validation, rmcp tool results, web
extraction, and tool schema/no-op guards. CLI/web/TUI end-to-end behavior is
exercised manually against a mock OpenAI-compatible SSE server.

Performance probes live in `benches/` and run with `cargo bench`: session
load/resume (`core/benches/resume.rs`), syntax highlighting
(`tui/benches/highlight.rs`), and live LSP cold/warm latency
(`core/benches/lsp_latency.rs`). The LSP probe skips when `rust-analyzer` is not
on PATH.

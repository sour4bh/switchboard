# switchboard

A single local proxy daemon that sits in front of Claude Code (and other
LLM-CLI harnesses) to do routing, prompt-cache warming, and per-session
observability — one process instead of a stack of thin proxies.

Claude Code honors `ANTHROPIC_BASE_URL`, so switchboard is a plain loopback
reverse proxy: **no TLS interception, no MITM.** It forwards requests
byte-for-byte and only ever observes.

## What it does today

- **Router.** Model-name rules (`claude-*` → anthropic, `*` → your NIM/OpenRouter
  upstream) pick the upstream per request.
- **Cache warming.** When the main agent is blocked on a subagent for longer than
  the 5-minute prompt-cache TTL, switchboard replays the main agent's last request
  as a `max_tokens: 1` warm to keep its cached prefix alive — so the next real turn
  pays a cheap cache read instead of a full rewrite. (Port of
  [claude-thermos](https://github.com/izeigerman/claude-thermos)'s mechanics.)
- **Observability.** Every `/v1/messages` turn is logged per session as JSONL
  events plus a rolling `summary.json` with the measured warming savings.
- **Streaming passthrough.** SSE responses stream through untouched with zero added
  latency; usage is parsed off a tee, never by buffering the body.
- **Cross-format translation.** Three client surfaces (`/v1/messages`,
  `/v1/chat/completions`, `/v1/responses`) can each reach an upstream speaking any
  of those formats — so Claude Code can drive an OpenAI-compatible provider, and
  Codex or any OpenAI-shaped tool can drive an Anthropic one.

- **Managed credentials + account pooling.** A route can draw on credentials
  switchboard owns instead of the client's, and spread load across several
  subscriptions — with per-session account affinity, quota tracking, and
  automatic failover when one account is rate-limited.

## The one invariant

**switchboard proxies; it does not modify.** When the client's format matches the
upstream's, the request and response bodies are forwarded *byte-for-byte* — never
re-serialized. That is what keeps prompt caching working and preserves every
provider-specific field switchboard doesn't model (`cache_control` breakpoints,
server tools, `container` reuse, beta flags). Two integration tests assert this
byte-identity directly.

Translation happens **only** when the formats differ, and is lossless for
everything both formats can express: system prompts, multi-part content, images,
tool definitions, tool calls and results, reasoning, stop reasons, and usage. The
one deliberate rewrite is the configured model alias.

### Known translation limits

Crossing formats cannot preserve what the target format has no way to say:

| Dropped when crossing | Why |
|---|---|
| Anthropic `cache_control` breakpoints | No OpenAI equivalent; prompt caching is provider-managed there |
| Anthropic server tools (`web_search`, `code_execution`) | Executed provider-side; not expressible as an OpenAI function |
| `thinking` block signatures | Anthropic-specific replay token |
| `stop_sequences` → Responses API | No equivalent field |
| Responses statefulness (`previous_response_id`, `store`, `truncation`) | Anthropic has no server-side response store |
| Any other top-level field the target format doesn't define | The target provider `400`s on fields it doesn't know, so unmodeled fields are dropped rather than replayed. On a *same-format* round trip they are preserved exactly |
| Provider auth/version headers (`x-api-key`, `anthropic-*`, `openai-*`) | Stripped so one provider's credential never reaches another; `authorization: Bearer` is kept as the cross-provider channel |

A crossing request also needs a credential the *target* accepts: either mark the
route `auth = "managed"` so switchboard injects one from its own account pool
(see [Multiple subscriptions](#multiple-subscriptions)), or pass one yourself via
`authorization: Bearer`.

## Build

```sh
cargo build --release
# binary at target/release/switchboard
```

## Configure

Write `~/.switchboard/config.toml` (run `switchboard serve` with no config to see a
commented sample):

```toml
listen = "127.0.0.1:4141"          # loopback only

[routes.anthropic]
base_url = "https://api.anthropic.com"
format = "anthropic"                # anthropic | openai.chat | openai.responses
warm = true                         # cache warming (Anthropic format only)

[routes.nim]
base_url = "http://localhost:3000"    # any OpenAI-compatible upstream
format = "openai.chat"

# auth = "passthrough" (default) forwards the client's own credential.
# auth = "managed" strips it and injects one from the account pool instead.
# [routes.anthropic]
# auth = "managed"

# Optional per-route model aliases — the one sanctioned body rewrite.
[routes.nim.models]
"claude-sonnet-5" = "gpt-5"

# Ordered, first match wins. The final rule MUST be "*".
[[rules]]
model = "claude-*"
route = "anthropic"

[[rules]]
model = "*"
route = "nim"

[warming]                           # defaults shown; all optional
idle_threshold_sec = 270
warm_interval_sec = 270
max_cycles = 4                      # or "auto" for unlimited
subagent_active_window_sec = 540
poll_interval_sec = 5

[logs]
dir = "~/.switchboard/logs"
summary_flush_interval_sec = 15
session_idle_timeout_sec = 1800

[accounts]                          # only used by auth = "managed" routes
dir = "~/.switchboard/auth"
strategy = "best"                   # best | next-available | consume-first
threshold = 0.9                     # utilization at which new sessions move on
margin = 0.1                        # hysteresis, so accounts don't ping-pong
```

## Multiple subscriptions

Give switchboard a credential per subscription, then mark a route
`auth = "managed"`:

```sh
switchboard login anthropic --account work       # durable: refreshed automatically
switchboard login anthropic --account personal   # sign into the other one in the browser
switchboard accounts add anthropic ci --stdin    # or a raw API key
switchboard accounts list
```

To try it out without logging in, you can copy a credential from a CLI you are
already signed into — but see the section below: those are not refreshed, so
they stop working within hours.

```sh
switchboard accounts import claude-code work     # from Claude Code's store
switchboard accounts import codex codex          # from ~/.codex/auth.json
```

Credentials are stored one file per account under `~/.switchboard/auth`, mode
`0600`, and are never logged, never written to the event log, and never included
in `/status`.

How accounts are chosen:

- **A session pins to one account.** Prompt cache is per-account, so moving a
  live session would throw away its cached prefix. A session only moves when its
  account becomes unusable.
- **New sessions** go to the account the strategy prefers — most remaining quota
  (`best`), first in label order (`next-available`), or the soonest-resetting
  window first (`consume-first`, use-it-or-lose-it).
- **Quota is learned passively** from `anthropic-ratelimit-unified-*` response
  headers. No polling, no extra requests.
- **A 429 fails over.** The account is marked spent (honoring `retry-after`), the
  request is replayed once on another account, and an `account_switched` event is
  logged. A rate-limited request consumed nothing upstream, which is why this one
  POST retry is safe.
- **When every account is spent**, switchboard answers `429` with `retry-after`
  rather than hammering the upstream.

`switchboard status` reports each account's 5h / 7d utilization, reset times, and
how many sessions are pinned to it.

### Imported vs. logged-in credentials

Subscription access tokens last only a few hours, so a credential switchboard
cannot renew is good for less than a workday. There are two kinds, and
`accounts list` labels each one:

| Origin | How you get it | Refreshed? |
|---|---|---|
| `imported` | `accounts import` — copied out of another tool's store | **No.** Used until it expires, then it is dead |
| `login` | `switchboard login` — switchboard's own OAuth client | Yes, automatically, ahead of each expiry |

Imported credentials are deliberately never refreshed. They share a refresh
token with the CLI they were copied from, and if the provider rotates refresh
tokens on use, renewing one here would invalidate that CLI's session — logging
you out of a tool switchboard exists to serve. So import is a bootstrap for
trying things out; `switchboard login` is what you run for real:

```sh
switchboard login anthropic --account work
switchboard login anthropic --account personal   # log into the other one in the browser
```

Each login is a separate token family, which is also why adding a second
subscription needs no logging out of anything.

The flow prints a URL, you approve it, and the page shows a code you paste back
— the same flow the official CLI uses, because this OAuth client has no loopback
redirect registered.

## Run

```sh
switchboard serve                   # foreground daemon
```

Then point Claude Code at it:

```sh
ANTHROPIC_BASE_URL=http://127.0.0.1:4141 claude
```

Flags: `--config <path>`, `--listen <addr>` (loopback only), `--no-warm`.

## Inspect

```sh
switchboard status                  # live JSON: sessions, in-flight, warms, tokens
switchboard stats                   # aggregate savings table across all sessions
curl localhost:4141/v1/models       # every model switchboard can route
```

`GET http://127.0.0.1:4141/status` returns the same snapshot as JSON.

## Savings accounting

`summary.json` (and `switchboard stats`) report savings in **base-input-token
units** — token counts already weighted by their cache multiplier. Multiply
`net_savings` by your model's per-input-token price for dollars:

```
dollars ≈ net_savings × (input token price)
```

## Logs

```
~/.switchboard/logs/<session_id>/
├── events.jsonl    # every request/response + warming decision
└── summary.json    # rolling savings rollup (atomic; safe to read anytime)
```

## Notes

- switchboard **only** binds loopback — it forwards bearer credentials and refuses
  non-loopback listen addresses.
- Auth headers (`x-api-key`, OAuth `authorization` + `anthropic-beta`) are replayed
  verbatim and never written to disk, `/status`, or logs.
- No total request timeout (a streaming turn can run many minutes); warm requests
  get their own 60s timeout.

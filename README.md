# switchboard

A single local proxy daemon that sits in front of Claude Code (and other
LLM-CLI harnesses) to do routing, prompt-cache warming, and per-session
observability — one process instead of a stack of thin proxies.

Claude Code honors `ANTHROPIC_BASE_URL`, so switchboard is a plain loopback
reverse proxy: **no TLS interception, no MITM.** It forwards requests
byte-for-byte and only ever observes.

## What it does today (Phase A)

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

Cross-provider translation (use your OpenAI/Codex sub from Claude Code and vice
versa) and multi-account pooling for two Claude Max subscriptions are the planned
Phase B / Phase C — see `docs`/the plan.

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
warm = true                         # cache warming (Anthropic only)

[routes.nim]
base_url = "http://localhost:3000"    # any OpenAI-compatible upstream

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
```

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

# switchboard

**One local proxy for Claude Code and other LLM CLIs: route every request to the right model, keep your prompt cache warm while subagents run, and see what each session costs.**

Point Claude Code at `http://127.0.0.1:4141` and switchboard sits between it and your providers. It is a plain loopback reverse proxy that Claude Code reaches through `ANTHROPIC_BASE_URL`, so there is no TLS interception and no MITM. One Rust binary replaces a stack of thin single-purpose proxies.

```sh
switchboard serve
ANTHROPIC_BASE_URL=http://127.0.0.1:4141 claude
```

## Why switchboard

**Long agent runs waste cache.** Claude's prompt cache expires after 5 minutes. When the main agent waits on a subagent for longer than that, its next turn pays to rewrite the whole cached prefix. switchboard notices the wait and sends a tiny `max_tokens: 1` warm request that keeps the prefix alive, so the next real turn reads from cache instead.

**One CLI, many upstreams.** Send `claude-*` models to Anthropic and everything else to an OpenAI-compatible endpoint such as NIM or OpenRouter, with rules you write once in a config file.

**You can see what happened.** Every turn is logged per session, with a rolling summary of tokens used and tokens saved by warming.

**It never gets in the way.** When the client and upstream speak the same format, bytes go through untouched. Prompt caching, `cache_control` breakpoints, server tools and beta flags all keep working, and streaming adds no latency.

## Features

- **Model routing.** Ordered glob rules on the model name pick the upstream for each request. First match wins, and the last rule is always `*`.
- **Prompt-cache warming.** Detects when the main agent is blocked on a subagent and replays its last request as a 1-token warm, capped by `max_cycles` so a dead session can't keep spending. The mechanics are a port of [claude-thermos](https://github.com/izeigerman/claude-thermos).
- **Per-session observability.** JSONL events for every `/v1/messages` turn plus an atomic `summary.json` with measured warming savings.
- **Streaming passthrough.** SSE streams through as it arrives. Usage is read from a tee, never by buffering the body.
- **Cross-format translation.** `/v1/messages`, `/v1/chat/completions` and `/v1/responses` clients can each reach an upstream that speaks any of the three. Claude Code can drive an OpenAI-compatible provider, and Codex or any OpenAI-shaped tool can drive an Anthropic one.
- **Model aliases.** Map a model name per route, for example `claude-sonnet-5` to `gpt-5`. This is the only rewrite switchboard makes to a same-format request.
- **Loopback only.** switchboard refuses to listen on a non-loopback address, and credentials never reach the logs or `/status`.

## Quick start

You need a Rust toolchain with edition 2024 support.

```sh
cargo build --release
# binary at target/release/switchboard
```

Run `switchboard serve` with no config to print a commented sample, then write `~/.switchboard/config.toml`. A minimal setup with two upstreams:

```toml
listen = "127.0.0.1:4141"

[routes.anthropic]
base_url = "https://api.anthropic.com"
format = "anthropic"
warm = true

[routes.other]
base_url = "http://localhost:3000"   # any OpenAI-compatible upstream
format = "openai.chat"

[[rules]]
model = "claude-*"
route = "anthropic"

[[rules]]
model = "*"
route = "other"
```

Start the daemon and point Claude Code at it:

```sh
switchboard serve
ANTHROPIC_BASE_URL=http://127.0.0.1:4141 claude
```

Check it's working:

```sh
switchboard status             # live sessions, in-flight requests, warms, tokens
curl localhost:4141/v1/models  # every model switchboard can route
```

## How it stays out of the way

**switchboard proxies; it does not modify.** When the client's format matches the upstream's, request and response bodies are forwarded byte for byte and never re-serialized. That is what keeps prompt caching working and preserves every provider-specific field switchboard doesn't model (`cache_control` breakpoints, server tools, `container` reuse, beta flags). Two integration tests assert this byte identity directly.

Translation happens only when the formats differ. It is lossless for everything both formats can express: system prompts, multi-part content, images, tool definitions, tool calls and results, reasoning, stop reasons and usage.

### Known translation limits

Crossing formats can't keep what the target format has no way to say:

| Dropped when crossing | Why |
|---|---|
| Anthropic `cache_control` breakpoints | No OpenAI equivalent; prompt caching is provider-managed there |
| Anthropic server tools (`web_search`, `code_execution`) | Executed provider-side; not expressible as an OpenAI function |
| `thinking` block signatures | Anthropic-specific replay token |
| `stop_sequences` to the Responses API | No equivalent field |
| Responses statefulness (`previous_response_id`, `store`, `truncation`) | Anthropic has no server-side response store |
| Any other top-level field the target format doesn't define | The target provider rejects unknown fields with a `400`, so they are dropped. On a same-format round trip they are preserved exactly |
| Provider auth and version headers (`x-api-key`, `anthropic-*`, `openai-*`) | Stripped so one provider's credential never reaches another; `authorization: Bearer` is kept as the cross-provider channel |

A crossing request also needs a credential the target accepts. switchboard forwards the client's own credential, so pass one the target accepts with `authorization: Bearer`.

## Configuration reference

Every option, with defaults:

```toml
listen = "127.0.0.1:4141"          # loopback only

[routes.anthropic]
base_url = "https://api.anthropic.com"
format = "anthropic"                # anthropic | openai.chat | openai.responses
warm = true                         # cache warming (Anthropic format only)

[routes.other]
base_url = "http://localhost:3000"
format = "openai.chat"

# Optional per-route model aliases, the one sanctioned body rewrite.
[routes.other.models]
"claude-sonnet-5" = "gpt-5"

# Ordered, first match wins. The final rule MUST be "*".
[[rules]]
model = "claude-*"
route = "anthropic"

[[rules]]
model = "*"
route = "other"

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

`switchboard serve` flags: `--config <path>`, `--listen <addr>` (loopback only), `--no-warm`.

## Observability

```sh
switchboard status   # live JSON snapshot: sessions, in-flight, warms, tokens
switchboard stats    # aggregate savings table across all sessions
```

`GET http://127.0.0.1:4141/status` returns the same snapshot as JSON.

Logs are written per session:

```
~/.switchboard/logs/<session_id>/
├── events.jsonl    # every request/response and warming decision
└── summary.json    # rolling savings rollup (atomic; safe to read anytime)
```

Savings in `summary.json` and `switchboard stats` are reported in base-input-token units, meaning token counts already weighted by their cache multiplier. Multiply `net_savings` by your model's input-token price to get dollars:

```
dollars ≈ net_savings × (input token price)
```

## Security notes

- switchboard only binds loopback. It forwards bearer credentials, so it refuses non-loopback listen addresses.
- Auth headers (`x-api-key`, OAuth `authorization` plus `anthropic-beta`) are replayed verbatim and never written to disk, `/status` or logs.
- There is no total request timeout, because a streaming turn can run for many minutes. Warm requests get their own 60-second timeout.

## Development

```sh
cargo test                              # offline test suite against local mocks
cargo test --test network -- --ignored  # real HTTPS smoke test
cargo clippy --all-targets && cargo fmt --check
```

Contributor notes, including the module map and known traps, are in [AGENTS.md](AGENTS.md). See [CONTRIBUTING.md](CONTRIBUTING.md) to propose a change and [SECURITY.md](SECURITY.md) to report a vulnerability.

## License

MIT. See [LICENSE](LICENSE).

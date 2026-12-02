# switchboard

**Claude Code's prompt cache goes cold while subagents work. switchboard keeps it warm.**

A local proxy, written in Rust, that you put in front of Claude Code with one environment variable. Compared with running `claude` straight against the API, same-format traffic is unchanged; switchboard adds cache warming, model routing and a per-session log of what each run used.

[Quick start](#quick-start) · [How it works](#how-it-works) · [Limits](#limits-and-status) · [Privacy](#privacy) · [Configuration](#configuration-reference) · [Contributing](CONTRIBUTING.md)

[![CI](https://github.com/sour4bh/switchboard/actions/workflows/ci.yml/badge.svg)](https://github.com/sour4bh/switchboard/actions/workflows/ci.yml)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)
[![Written in Rust](https://img.shields.io/badge/written%20in-Rust-orange.svg?logo=rust)](Cargo.toml)
![Status: alpha](https://img.shields.io/badge/status-alpha-yellow.svg)

```
claude ──► switchboard (127.0.0.1:4141) ──► the upstream your rules pick
                │
                ├─ same format: bytes forwarded untouched
                ├─ main agent idle, subagent busy: 1-token warm keeps its cache alive
                └─ ~/.switchboard/logs/<session>/: token counts and warm events
```

*Diagram, not a screenshot. Read it left to right: one hop on your machine, then your provider.*

No TLS interception, no certificate to install, no telemetry. It listens on loopback only and sends traffic nowhere but the upstreams you configure.

## Quick start

There is no published release yet, so build from source with a Rust toolchain that supports edition 2024 (CI uses 1.92).

```sh
git clone https://github.com/sour4bh/switchboard && cd switchboard
cargo install --locked --path .        # builds switchboard and puts it on your PATH
switchboard serve                      # with no config, prints a commented sample and exits
```

Save this as `~/.switchboard/config.toml`. It sends every model to Anthropic and turns warming on:

```toml
[routes.anthropic]
base_url = "https://api.anthropic.com"
format = "anthropic"
warm = true

[[rules]]
model = "*"
route = "anthropic"
```

Then run Claude Code through it:

```sh
switchboard serve                                  # foreground; Ctrl-C flushes logs and stops
ANTHROPIC_BASE_URL=http://127.0.0.1:4141 claude    # in a second terminal
```

**Verify:** send one prompt, then run `switchboard status`. Your session shows up with its lineages and token counts.

```sh
switchboard status     # live JSON: routes, sessions, in-flight requests, warms, tokens
switchboard stats      # per-session table: warms, cache reads, rewrites avoided, net savings
switchboard serve --no-warm    # same proxy with warming off, to compare a run
```

To run Claude Code directly again, unset `ANTHROPIC_BASE_URL`.

## Why it exists

**Long subagent runs let the main agent's cache expire.** Anthropic's prompt cache lives for 5 minutes by default. When the main agent waits longer than that on a subagent, its next turn pays to write the whole cached prefix again. switchboard notices the wait and replays the main agent's last request with `max_tokens: 1`, which reads the cache and refreshes its lifetime instead.

**Warming has a hard ceiling.** `max_cycles` (default 4) caps warms per wait, so a session that never resumes stops spending.

**One CLI, several upstreams.** Ordered glob rules on the model name pick the upstream, for example `claude-*` to Anthropic and everything else to an OpenAI-compatible server.

**You can see what a session did.** Every `/v1/messages` turn is logged with its token usage, and a rolling `summary.json` totals warms and estimated savings.

**It stays out of the way.** Same-format requests and responses pass through byte for byte, so `cache_control` breakpoints, server tools and beta flags keep working, and streams arrive as the upstream sends them.

## How it works

switchboard is a reverse proxy on `127.0.0.1:4141`. It reads each request's `model` to pick a route, then either forwards the original bytes (client and upstream speak the same format) or translates between the Anthropic Messages, OpenAI Chat Completions and OpenAI Responses formats. Requests with no model, such as Claude Code's `/api/hello` probe, go to your Anthropic-format route.

For warming, it groups each Claude Code session's requests into lineages: requests that share a model, tool set and system prompt, the parts a cached prefix starts with. The earliest lineage with tools is the main agent; the others are subagents. Every 5 seconds the warmer checks each session. When the main agent has been idle for 270 seconds while a subagent was active in the last 540, it sends the warm straight to the same upstream with the same headers. When the main agent sends a real request again, the wait ends and its counter resets. The warming logic is a port of [claude-thermos](https://github.com/izeigerman/claude-thermos).

Savings are counted in base-input-token units: each warm's cache read is weighted at 0.1, and the prefix rewrite it avoided, credited when the main agent resumes, at 1.25. `net_savings` is the difference, so it reads as input tokens saved at the base rate.

## Limits and status

**Alpha, version 0.1.0.** CI builds and tests on Linux. Other platforms may work but are not tested.

- **Savings are unproven live.** The test suite runs against local mocks. Against the real API, passthrough caching, usage parsing and warm firing have been checked by hand. The step that credits savings, a resume after a warm, has not been observed live yet. A session that ends during a subagent run pays for its warms and gets nothing back.
- **Warming works on Anthropic-format routes only**, and only for sessions that carry Claude Code's session id. OpenAI-format clients are routed and translated but not tracked per session.
- **Warm state lives in memory.** Restarting switchboard forgets every session's last request, so no warm fires until the main agent sends another.
- **Translators have fewer live miles than passthrough.** If an upstream already speaks your client's format, route it as same-format.
- **Crossing formats drops what the target can't express.** See the table below.
- **No total request timeout**, because a streaming turn can run for many minutes. Warm requests time out after 60 seconds.

<details>
<summary>What is dropped when a request crosses formats</summary>

| Dropped | Why |
|---|---|
| Anthropic `cache_control` breakpoints | No OpenAI equivalent; caching is provider-managed there |
| Anthropic server tools (`web_search`, `code_execution`) | Run provider-side; not expressible as an OpenAI function |
| `thinking` block signatures | Anthropic-specific replay token |
| `stop_sequences` to the Responses API | No equivalent field |
| Responses state (`previous_response_id`, `store`, `truncation`) | Anthropic has no server-side response store |
| Other top-level fields the target doesn't define | The target rejects unknown fields with a `400`; same-format traffic keeps them |
| Provider headers (`x-api-key`, `anthropic-*`, `openai-*`) | Stripped so one provider's credential never reaches another |

Translation carries system prompts, multi-part content, images, tool definitions, tool calls and results, reasoning, stop reasons and usage. A crossing request keeps `authorization: Bearer`, so send a credential the target accepts that way.

</details>

## Privacy

- **Where traffic goes.** Each request goes to the upstream its rule picks, and warms go to the main agent's upstream. switchboard makes no other outbound calls.
- **What it holds in memory.** The full request and response bodies pass through it. For each session's main agent it keeps the last request body and its headers, credential included, so it can replay a warm. That copy is never written anywhere.
- **What it writes to disk.** Under `~/.switchboard/logs/<session_id>/`: `events.jsonl` with timestamps, the session id, an 8-character lineage hash, token counts, warm decisions and upstream error codes and messages, plus `summary.json` with the totals. No prompt or response text, and no credentials.
- **Whose credential.** It never adds one of its own. Each request carries the credential your client sent, and switchboard refuses to listen on anything but a loopback address.

Report security problems through [SECURITY.md](SECURITY.md).

## Configuration reference

<details>
<summary>Every option, with defaults</summary>

```toml
listen = "127.0.0.1:4141"          # loopback only

[routes.anthropic]
base_url = "https://api.anthropic.com"
format = "anthropic"                # anthropic | openai.chat | openai.responses (default anthropic)
warm = true                         # default false; needs format = "anthropic"

[routes.other]
base_url = "http://localhost:3000"  # any OpenAI-compatible server
format = "openai.chat"

# Optional model aliases, applied when a request is translated for this route.
[routes.other.models]
"claude-sonnet-5" = "gpt-5"

# Ordered, first match wins. Only `*` wildcards. The final rule must be "*".
[[rules]]
model = "claude-*"
route = "anthropic"

[[rules]]
model = "*"
route = "other"

[warming]
enabled = true
idle_threshold_sec = 270            # main agent idle this long before a warm
warm_interval_sec = 270             # gap between warms
max_cycles = 4                      # warms per wait, or "auto" for no cap
subagent_active_window_sec = 540    # a subagent counts as active this long after its last request
poll_interval_sec = 5

[logs]
dir = "~/.switchboard/logs"
summary_flush_interval_sec = 15
session_idle_timeout_sec = 1800     # idle sessions are retired after this
```

`switchboard serve` flags: `--config <path>`, `--listen <addr>` (loopback only), `--no-warm`.
`switchboard stats` flags: `--logs-dir <path>`, `--json`. `switchboard status` flag: `--addr <addr>`.
`GET /status` returns the same snapshot as `switchboard status`. `GET /v1/models` lists model names that appear literally in your rules or as alias keys; wildcard patterns are not listed.
Set `SWITCHBOARD_LOG` (for example `debug`) to change log verbosity.

</details>

## Contributing

```sh
cargo test                              # offline suite against local mocks
cargo test --test network -- --ignored  # one real HTTPS handshake
cargo clippy --all-targets && cargo fmt --check
```

Start with [AGENTS.md](AGENTS.md) for the module map and known traps, then [CONTRIBUTING.md](CONTRIBUTING.md).

## License

MIT. See [LICENSE](LICENSE).

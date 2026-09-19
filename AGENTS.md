# CLAUDE.md

Guidance for Claude Code working in this repository.

## What this is

A single local Rust daemon (edition 2024, tokio + axum + reqwest) that Claude Code and
other LLM CLIs point at via `ANTHROPIC_BASE_URL`. Loopback reverse proxy — **no TLS
interception, no MITM**. It does routing, prompt-cache warming, per-session
observability, and cross-format translation. Replaces a stack of thin proxies; absorbs
claude-thermos (warming, ported 1:1), CLIProxyAPI (multi-format), claude-swap (multi-account).

## The one invariant

**switchboard proxies; it does not modify.** When the client's wire format matches the
upstream's, request and response bodies forward **byte-for-byte** — never re-serialized.
That is what keeps prompt caching working and preserves every provider field switchboard
doesn't model (`cache_control`, server tools, `container`, beta flags). Verified live: a
turn through the proxy reported `cache_read_input_tokens: 73713`, matching direct.

Translation happens **only** on format-crossing pairs. Model aliasing is the single
sanctioned rewrite.

## Module map (`src/`)

| File | Responsibility |
|---|---|
| `proxy.rs` | Request pipeline: parse → ingress format → route → header hygiene → observe → send → 429 failover |
| `config.rs` | Config/Route/Rule/Glob, fail-fast `load()`, `pick_route` |
| `state.rs` | Lineage/session state machines, `SummaryAccum`, `AppState` (sessions + pool mutexes) |
| `warmer.rs` | Thermos-parity warm decision + dispatch |
| `usage.rs` | Incremental usage parser (SSE or JSON, auto-detect) |
| `tee.rs` | Drop-safe streaming tee; take-once finalizer |
| `eventlog.rs` | Dedicated writer thread, atomic summary rename |
| `flush.rs` / `stats.rs` | Dirty-summary flush + idle retirement; `stats` table and `/status` |
| `ir.rs` + `format/` | Neutral IR and the 3 wire-format adapters (2N adapters, not N²) |
| `translate.rs` | Crossing pipeline + `TranslatingBody` |
| `auth/` | `store` (credentials), `pool` (accounts), `quota`, `oauth` (**parked**, see below) |
| `refresher.rs` | Renews `Login`-origin credentials (inert today) |

**Locking discipline:** `parking_lot::Mutex`, guard **never** held across `.await`, no
nesting of the sessions and pool locks. Serialization and channel sends happen outside.

## Traps that have already cost real time

Read these before touching the relevant area — each was a live bug, not a hypothetical.

- **`reqwest` needs the `rustls` feature.** `rustls-native-certs` is an optional
  *dependency*, not a feature: naming it links a cert loader and **no TLS stack**, so every
  `https://` upstream fails with "error sending request". 197 tests passed while the binary
  could not open a TLS connection to anything. `default-features = false` is still
  load-bearing (drops gzip/brotli auto-decompression, which would corrupt the tee).
- **`security find-generic-password` needs `-a`.** Several keychain items share the service
  name `Claude Code-credentials` (one per unix account). Without `-a` you get an arbitrary
  one, possibly a long-expired one. `store.rs` reads each candidate and
  keeps the longest-lived. Subscription access tokens last only ~5h.
- **`ChatRequest.passthrough` must be cleared when crossing formats.** Renderers replay it
  verbatim; on a crossing render that ships the source provider's private fields into the
  target, which 400s (Anthropic rejects Codex's `store`, OpenAI rejects `container`).
  Cleared in `translate::request` — the only place that knows both formats.
- **OpenAI message `content` is a string, not an array of parts.** Chat Completions types
  assistant content as `string | null`; NIM rejects the array form. The parts array is only
  emitted when an image requires it.
- **Model-less requests do not use the `*` rule.** Claude Code probes `/api/hello` with no
  `model`; the catch-all shipped Anthropic's own control-plane calls to the fallback
  upstream. `pick_route` sends them to the fronted provider instead.
- **Tests written against mocks pin whatever the code did.** Three separate fixes required
  correcting a test that had confidently encoded the bug. Prefer a live check.

## Verified live vs. mock-only

Everything in `tests/` talks to a local plain-HTTP mock. What has actually been exercised
against the real API:

- ✅ byte-verbatim passthrough preserves prompt caching
- ✅ usage parser matches Claude Code's own reported numbers
- ✅ warming fires and reads cache with `cache_creation: 0` (refreshes TTL at 0.1× instead
  of a 1.25× rewrite); 4-cycle cap holds; lineage detection picks the tool-bearing main
- ✅ session/lineage/event pipeline survives total upstream failure
- ❌ `resume_detected` → `rewrite_avoided_tokens` — the link that turns warming into
  *savings* has never been observed. Warms cost immediately; payoff is only credited on
  resume, so a session that dies mid-subagent is pure cost (`max_cycles` caps it at 0.4×
  prefix vs 1.25× saved).

`tests/network.rs` is `#[ignore]`d; run it with `cargo test --test network -- --ignored`.

## Managed auth is PARKED — use `auth = "passthrough"`

`switchboard login` does **not** work. The authorize step is rejected ("Invalid request
format") and the contract was never established. `auth/oauth.rs` and `refresher.rs` are kept
but inert and marked unverified.

Reviving it means reverse-engineering an undocumented contract out of a compiled binary:
fragile, and of dubious standing. **If multi-subscription switching is revisited, use
claude-swap's approach instead** — never act as an OAuth client; swap which stored
credential the official CLI reads and let it authenticate itself. The account pool (quota
windows, thresholds, strategies, hysteresis) drives that unchanged.

`Credential.origin` gates this mechanically: only `Login` origin is ever refreshed, because
an `Imported` credential shares its refresh token with the CLI it came from. An absent
`origin` on disk decodes to `Imported` — provenance-unknown must not be refreshed.

## Relationship to `proxyai`

proxyai is a TS/Hono NIM proxy in daily use, so **its shapes are production-proven
and this repo's are not**. It serves `/v1/messages` (Anthropic→NIM), `/v1/chat/completions`
(passthrough), and `/v1/responses` (Codex→NIM).

Consequence: the `nim` route here is configured `format = "anthropic"` — an **identity
pair**, forwarding bytes to proxyai, which does the translation it has already proven. Do
not "fix" this to `openai.chat`; that would re-encode with a far less exercised translator
and bypass proxyai's limiter, aliases, and 429 handling.

It follows that switchboard's `openai.chat` / `openai.responses` translators have **no
caller on this machine**. Their only unique path is Codex → real Anthropic, which needs
managed auth (parked). Do not invest in them without a caller.

switchboard's non-overlapping value is: model routing across upstreams, cache warming,
per-session savings accounting.

## Commands

```sh
cargo test                              # 199 tests, all offline
cargo test --test network -- --ignored  # real HTTPS smoke
cargo clippy --all-targets && cargo fmt --check
switchboard serve                       # foreground; ~/.switchboard/config.toml
switchboard status | stats              # live snapshot | savings table
```

Config `~/.switchboard/config.toml`, logs `~/.switchboard/logs/<session>/`, listen
`127.0.0.1:4141` (loopback enforced).

## Commits

Commit messages must be a **single subject line** — a hook blocks multi-line `-m`. Put the
reasoning in code comments or the PR body.

# Contributing to switchboard

Thanks for helping. Bug reports, translator fixes and pull requests are all welcome.

## Before you start

Read [AGENTS.md](AGENTS.md). It has the module map, the one invariant (same-format traffic passes through byte for byte), and the traps that have already cost real time.

For anything bigger than a small fix, open an issue first and describe the change. Security problems go through [SECURITY.md](SECURITY.md), not a public issue.

## Run the checks

You need a Rust toolchain with edition 2024 support. CI uses Rust 1.92 and runs:

```sh
cargo fmt --all --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
```

The tests run offline against local mock upstreams. `cargo test --test network -- --ignored` makes a real HTTPS request and is not part of CI.

## Rules for changes

- **Don't re-serialize same-format traffic.** If your change touches the passthrough path, keep the byte-identity tests passing and add one if you add a path.
- **Never log a credential.** No API key or `authorization` value in the event log, `summary.json`, `/status` or tracing output.
- **Prefer a live check for provider behavior.** Tests against mocks pin whatever the code did. When a change depends on how a real provider responds, say in the pull request whether you checked it live.
- **Docs move with the code.** Update the README's configuration reference when you add or change an option.

## Pull requests

Keep each pull request to one change and each commit message to one subject line. Describe what changes for someone running switchboard and how you checked it. The pull request template has the checklist.

## Releases

Maintainers bump `version` in `Cargo.toml` and push a `vX.Y.Z` tag on `main`. The release workflow builds the Linux binary and attaches it to a GitHub release with a checksum.

## License

By contributing, you agree that your contributions are licensed under the [MIT License](LICENSE).

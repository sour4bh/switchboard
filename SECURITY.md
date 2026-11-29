# Security policy

switchboard sits between your LLM CLI and your providers and forwards your API keys and bearer tokens on every request. A flaw here can leak a credential or send it to the wrong provider, so security reports are welcome and taken seriously.

## Report a vulnerability

Please report privately through GitHub's private vulnerability reporting:

1. Go to the repository's **Security** tab.
2. Click **Report a vulnerability**, or open [a new advisory](https://github.com/sour4bh/switchboard/security/advisories/new) directly.
3. Describe the issue, the version or commit, your config with keys and hostnames removed, and the steps to reproduce it.

Do not open a public issue, pull request or discussion for a security problem, and never include a real API key or token.

## Supported versions

Only the latest release and `main` get security fixes.

## In scope

- **Credential leaks.** An API key, `authorization` header or other credential reaching the event log, `summary.json`, `/status`, `switchboard stats`, tracing output or an error message.
- **Cross-provider leaks.** A crossing request carrying one provider's credential or private fields to another provider's upstream.
- **Non-loopback exposure.** switchboard listening on anything other than a loopback address, by config, flag or default.
- **Body tampering.** A same-format request or response altered in transit, other than the documented model alias.
- **Runaway spend.** Cache warming sending more warms for a session than a numeric `max_cycles` allows, or warming a session that has ended.

## Out of scope

- A process already running as your OS user, which can read your config and logs.
- What your upstream provider does with a request switchboard forwarded as you configured it.
- Routes you pointed at an upstream you don't trust.

If you are not sure whether something is in scope, report it anyway.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};

use serde::Deserialize;
use thiserror::Error;
use url::Url;

/// Runtime configuration, validated and normalized from the on-disk TOML.
#[derive(Debug, Clone)]
pub struct Config {
    pub listen: SocketAddr,
    pub routes: BTreeMap<String, Route>,
    pub rules: Vec<Rule>,
    pub warming: WarmingCfg,
    pub logs: LogsCfg,
    pub accounts: AccountsCfg,
}

#[derive(Debug, Clone)]
pub struct Route {
    /// Base URL (scheme validated) with any trailing slash stripped, so that
    /// `format!("{base_url}{path}{query}")` yields a well-formed upstream URL.
    /// Stored as a String rather than a `url::Url` because `Url` cannot represent
    /// a root base without a trailing '/', which would double the separator.
    pub base_url: String,
    /// Whether to warm this route's main-lineage cache. Only meaningful for Anthropic.
    pub warm: bool,
    /// The wire format this upstream speaks. When it equals the ingress format,
    /// the request body is forwarded byte-for-byte; otherwise it is translated.
    pub format: WireFormat,
    /// Model-name rewrites applied on the way out, e.g. `claude-sonnet-5 = "gpt-5"`.
    /// This is the ONE sanctioned body rewrite — everything else is preserved.
    pub models: BTreeMap<String, String>,
    /// Whose credential reaches this upstream.
    pub auth: AuthMode,
}

/// Where a route's upstream credential comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AuthMode {
    /// Forward whatever the client sent. The default, and what Phase A/B do.
    #[default]
    Passthrough,
    /// Strip the client's credential and inject one switchboard owns, drawn from
    /// the account pool for `provider`. Required for cross-subscription use and
    /// for quota-aware account switching.
    Managed { provider: crate::auth::Provider },
}

impl Route {
    /// The upstream model name for an incoming model, after alias mapping.
    /// Unmapped names pass through unchanged.
    pub fn map_model<'a>(&'a self, model: &'a str) -> &'a str {
        self.models.get(model).map(String::as_str).unwrap_or(model)
    }
}

/// Defaults matching the on-disk defaults, so callers constructing a Route
/// literally (tests, embedders) can `..Default::default()` the rest and stay
/// source-compatible as fields are added.
impl Default for Route {
    fn default() -> Route {
        Route {
            base_url: String::new(),
            warm: false,
            format: WireFormat::Anthropic,
            models: BTreeMap::new(),
            auth: AuthMode::Passthrough,
        }
    }
}

/// A supported LLM wire format. Ingress surfaces and egress routes are both
/// tagged with one; a matching pair means byte-verbatim passthrough.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WireFormat {
    /// Anthropic Messages API (`/v1/messages`).
    Anthropic,
    /// OpenAI Chat Completions (`/v1/chat/completions`).
    OpenaiChat,
    /// OpenAI Responses API (`/v1/responses`) — Codex CLI's native surface.
    OpenaiResponses,
}

impl WireFormat {
    pub fn as_str(&self) -> &'static str {
        match self {
            WireFormat::Anthropic => "anthropic",
            WireFormat::OpenaiChat => "openai.chat",
            WireFormat::OpenaiResponses => "openai.responses",
        }
    }

    fn parse(s: &str) -> Option<WireFormat> {
        match s {
            "anthropic" => Some(WireFormat::Anthropic),
            "openai.chat" => Some(WireFormat::OpenaiChat),
            "openai.responses" => Some(WireFormat::OpenaiResponses),
            _ => None,
        }
    }

    /// The request path this format's chat endpoint lives at.
    pub fn endpoint_path(&self) -> &'static str {
        match self {
            WireFormat::Anthropic => "/v1/messages",
            WireFormat::OpenaiChat => "/v1/chat/completions",
            WireFormat::OpenaiResponses => "/v1/responses",
        }
    }
}

#[derive(Debug, Clone)]
pub struct Rule {
    pub pattern: Glob,
    pub route: String,
}

#[derive(Debug, Clone)]
pub struct WarmingCfg {
    pub enabled: bool,
    pub idle_threshold_sec: f64,
    pub warm_interval_sec: f64,
    /// `None` means unlimited ("auto"); `Some(n)` caps warms per idle episode.
    pub max_cycles: Option<u32>,
    pub subagent_active_window_sec: f64,
    pub poll_interval_sec: f64,
}

/// Account-pool tunables, plus where credentials live on disk.
#[derive(Debug, Clone)]
pub struct AccountsCfg {
    pub dir: PathBuf,
    pub pool: crate::auth::pool::PoolConfig,
}

impl Default for AccountsCfg {
    fn default() -> AccountsCfg {
        AccountsCfg {
            dir: crate::auth::store::default_auth_dir(),
            pool: crate::auth::pool::PoolConfig::default(),
        }
    }
}

/// A starting point for building a `Config` in code (tests, embedders): fill in
/// `routes` and `rules` and take the rest. Not a servable config on its own —
/// `load()` is the validated path, and it enforces the terminal-rule invariant
/// that `pick_route` relies on.
impl Default for Config {
    fn default() -> Config {
        Config {
            listen: "127.0.0.1:4141".parse().expect("literal is a valid addr"),
            routes: BTreeMap::new(),
            rules: Vec::new(),
            warming: WarmingCfg {
                enabled: false,
                idle_threshold_sec: 270.0,
                warm_interval_sec: 270.0,
                max_cycles: Some(4),
                subagent_active_window_sec: 540.0,
                poll_interval_sec: 5.0,
            },
            logs: LogsCfg {
                dir: std::env::temp_dir(),
                summary_flush_interval_sec: 15.0,
                session_idle_timeout_sec: 1800.0,
            },
            accounts: AccountsCfg::default(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct LogsCfg {
    pub dir: PathBuf,
    pub summary_flush_interval_sec: f64,
    pub session_idle_timeout_sec: f64,
}

impl Default for LogsCfg {
    fn default() -> LogsCfg {
        LogsCfg {
            dir: std::env::temp_dir(),
            summary_flush_interval_sec: 15.0,
            session_idle_timeout_sec: 1800.0,
        }
    }
}

/// A minimal glob supporting only `*` (matches any run of characters, including empty).
/// No `?`, no character classes — model names never need them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Glob(String);

impl Glob {
    pub fn new(pattern: impl Into<String>) -> Glob {
        Glob(pattern.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn is_catch_all(&self) -> bool {
        self.0 == "*"
    }

    /// Match `text` against this pattern. Classic two-pointer wildcard match.
    pub fn matches(&self, text: &str) -> bool {
        glob_match(self.0.as_bytes(), text.as_bytes())
    }
}

fn glob_match(pattern: &[u8], text: &[u8]) -> bool {
    let (mut p, mut t) = (0usize, 0usize);
    // Backtrack anchors: where the last `*` was, and the text position to resume from.
    let (mut star, mut resume) = (usize::MAX, 0usize);
    while t < text.len() {
        if p < pattern.len() && pattern[p] == b'*' {
            star = p;
            resume = t;
            p += 1;
        } else if p < pattern.len() && pattern[p] == text[t] {
            p += 1;
            t += 1;
        } else if star != usize::MAX {
            // Mismatch under a `*`: absorb one more text byte into the star.
            p = star + 1;
            resume += 1;
            t = resume;
        } else {
            return false;
        }
    }
    // Trailing `*`s in the pattern match empty.
    while p < pattern.len() && pattern[p] == b'*' {
        p += 1;
    }
    p == pattern.len()
}

impl Config {
    /// Select the route for a model name. Total: the terminal `*` rule (enforced at load)
    /// guarantees a match. Returns the route name and its config.
    pub fn pick_route(&self, model: &str) -> (&str, &Route) {
        // A request with no model is not a model request at all — it is a
        // control-plane call the client makes against the base URL it was given
        // (Claude Code probes `/api/hello`, for one). Matching those against the
        // terminal "*" rule sends the provider's own endpoints to whatever
        // fallback upstream happens to be last, which is never right.
        if model.is_empty() {
            return self.home_route();
        }
        for rule in &self.rules {
            if rule.pattern.matches(model) {
                // route existence validated at load, so this lookup cannot miss.
                let route = &self.routes[&rule.route];
                return (rule.route.as_str(), route);
            }
        }
        // Unreachable given the terminal-rule invariant, but fail loud rather than panic-index.
        unreachable!("config has no terminal '*' rule; load() must reject that");
    }

    /// Where model-less requests go: the upstream switchboard is standing in for.
    ///
    /// Clients reach switchboard by having their provider base URL pointed at it,
    /// so the right target is the route speaking that provider's format —
    /// Anthropic, since that is the surface a base-URL override can redirect.
    /// With no such route configured, the terminal rule is all that is left.
    fn home_route(&self) -> (&str, &Route) {
        self.routes
            .iter()
            .find(|(_, r)| r.format == WireFormat::Anthropic)
            .map(|(n, r)| (n.as_str(), r))
            .unwrap_or_else(|| {
                let rule = self.rules.last().expect("load() requires a terminal rule");
                (rule.route.as_str(), &self.routes[&rule.route])
            })
    }
}

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("config file not found: {0}")]
    NotFound(PathBuf),
    #[error("failed to read config {path}: {source}")]
    Read {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("failed to parse config {path}: {source}")]
    Parse {
        path: PathBuf,
        source: toml::de::Error,
    },
    #[error("invalid config {path}:\n  - {}", .errors.join("\n  - "))]
    Invalid { path: PathBuf, errors: Vec<String> },
}

/// The default config path: ~/.switchboard/config.toml.
pub fn default_config_path() -> PathBuf {
    home_dir().join(".switchboard").join("config.toml")
}

/// A commented sample config, printed when no config file exists.
pub const SAMPLE_CONFIG: &str = r#"# ~/.switchboard/config.toml
listen = "127.0.0.1:4141"        # loopback only

[routes.anthropic]
base_url = "https://api.anthropic.com"
format = "anthropic"              # anthropic | openai.chat | openai.responses
warm = true                       # cache warming (Anthropic format only)

[routes.nim]
base_url = "http://localhost:3000"  # warm defaults to false
format = "openai.chat"

# Optional per-route model aliases — the one sanctioned body rewrite.
# [routes.nim.models]
# "claude-sonnet-5" = "gpt-5"

# Ordered, first match wins. The final rule MUST be "*".
[[rules]]
model = "claude-*"
route = "anthropic"

[[rules]]
model = "*"
route = "nim"

[warming]
enabled = true
idle_threshold_sec = 270
warm_interval_sec = 270
max_cycles = 4                    # or "auto" for unlimited
subagent_active_window_sec = 540
poll_interval_sec = 5

[logs]
dir = "~/.switchboard/logs"
summary_flush_interval_sec = 15
session_idle_timeout_sec = 1800

# Only used by routes with auth = "managed". Populate with
# `switchboard accounts import claude-code <label>`.
[accounts]
dir = "~/.switchboard/auth"
strategy = "best"                 # best | next-available | consume-first
threshold = 0.9
margin = 0.1
"#;

/// Load and validate the config at `path`. Fails fast, aggregating every validation error.
pub fn load(path: &Path) -> Result<Config, ConfigError> {
    if !path.exists() {
        return Err(ConfigError::NotFound(path.to_path_buf()));
    }
    let text = std::fs::read_to_string(path).map_err(|source| ConfigError::Read {
        path: path.to_path_buf(),
        source,
    })?;
    let raw: RawConfig = toml::from_str(&text).map_err(|source| ConfigError::Parse {
        path: path.to_path_buf(),
        source,
    })?;
    raw.finalize().map_err(|errors| ConfigError::Invalid {
        path: path.to_path_buf(),
        errors,
    })
}

// ---- Raw (on-disk) shapes ---------------------------------------------------

#[derive(Debug, Deserialize)]
struct RawConfig {
    #[serde(default = "default_listen")]
    listen: String,
    #[serde(default)]
    routes: BTreeMap<String, RawRoute>,
    #[serde(default)]
    rules: Vec<RawRule>,
    #[serde(default)]
    warming: RawWarming,
    #[serde(default)]
    logs: RawLogs,
    #[serde(default)]
    accounts: RawAccounts,
}

#[derive(Debug, Deserialize)]
#[serde(default)]
struct RawAccounts {
    dir: String,
    strategy: String,
    threshold: f64,
    margin: f64,
}

impl Default for RawAccounts {
    fn default() -> Self {
        RawAccounts {
            dir: "~/.switchboard/auth".to_string(),
            strategy: "best".to_string(),
            threshold: 0.9,
            margin: 0.1,
        }
    }
}

#[derive(Debug, Deserialize)]
struct RawRoute {
    base_url: String,
    #[serde(default)]
    warm: bool,
    /// Defaults to "anthropic" — the format switchboard was built around.
    #[serde(default = "default_format")]
    format: String,
    #[serde(default)]
    models: BTreeMap<String, String>,
    /// "passthrough" (default), or "managed" to draw from the account pool.
    #[serde(default)]
    auth: Option<String>,
}

fn default_format() -> String {
    "anthropic".to_string()
}

#[derive(Debug, Deserialize)]
struct RawRule {
    model: String,
    route: String,
}

#[derive(Debug, Deserialize)]
#[serde(default)]
struct RawWarming {
    enabled: bool,
    idle_threshold_sec: f64,
    warm_interval_sec: f64,
    max_cycles: MaxCycles,
    subagent_active_window_sec: f64,
    poll_interval_sec: f64,
}

impl Default for RawWarming {
    fn default() -> Self {
        RawWarming {
            enabled: true,
            idle_threshold_sec: 270.0,
            warm_interval_sec: 270.0,
            max_cycles: MaxCycles::Count(4),
            subagent_active_window_sec: 540.0,
            poll_interval_sec: 5.0,
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(default)]
struct RawLogs {
    dir: String,
    summary_flush_interval_sec: f64,
    session_idle_timeout_sec: f64,
}

impl Default for RawLogs {
    fn default() -> Self {
        RawLogs {
            dir: "~/.switchboard/logs".to_string(),
            summary_flush_interval_sec: 15.0,
            session_idle_timeout_sec: 1800.0,
        }
    }
}

/// `max_cycles` is either an integer cap or the string "auto" (unlimited).
#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum MaxCycles {
    Count(u32),
    Word(String),
}

impl MaxCycles {
    /// Returns Ok(None) for "auto", Ok(Some(n)) for a count, Err for a bad string.
    fn resolve(&self) -> Result<Option<u32>, String> {
        match self {
            MaxCycles::Count(n) => Ok(Some(*n)),
            MaxCycles::Word(w) if w == "auto" => Ok(None),
            MaxCycles::Word(w) => Err(format!(
                "warming.max_cycles must be an integer or \"auto\", got \"{w}\""
            )),
        }
    }
}

fn default_listen() -> String {
    "127.0.0.1:4141".to_string()
}

impl RawConfig {
    fn finalize(self) -> Result<Config, Vec<String>> {
        let mut errors: Vec<String> = Vec::new();

        // listen: must parse and be loopback (this proxy forwards bearer credentials).
        let listen = match self.listen.parse::<SocketAddr>() {
            Ok(addr) if addr.ip().is_loopback() => Some(addr),
            Ok(addr) => {
                errors.push(format!(
                    "listen must be a loopback address, got {addr} (switchboard forwards credentials; refusing non-loopback bind)"
                ));
                None
            }
            Err(e) => {
                errors.push(format!("listen is not a valid socket address: {e}"));
                None
            }
        };

        // routes: at least one, each with a valid http(s) base_url.
        if self.routes.is_empty() {
            errors.push("no [routes.*] defined".to_string());
        }
        let mut routes: BTreeMap<String, Route> = BTreeMap::new();
        for (name, raw) in &self.routes {
            let format = match WireFormat::parse(&raw.format) {
                Some(f) => Some(f),
                None => {
                    errors.push(format!(
                        "route \"{name}\": unknown format \"{}\" (expected anthropic, openai.chat, or openai.responses)",
                        raw.format
                    ));
                    None
                }
            };
            // "managed" draws from the pool for the provider implied by the
            // route's format, so the credential kind always matches the wire shape.
            let auth = match raw.auth.as_deref() {
                None | Some("passthrough") => Some(AuthMode::Passthrough),
                Some("managed") => format.map(|f| AuthMode::Managed {
                    provider: match f {
                        WireFormat::Anthropic => crate::auth::Provider::Anthropic,
                        WireFormat::OpenaiChat | WireFormat::OpenaiResponses => {
                            crate::auth::Provider::Openai
                        }
                    },
                }),
                Some(other) => {
                    errors.push(format!(
                        "route \"{name}\": unknown auth \"{other}\" (expected passthrough or managed)"
                    ));
                    None
                }
            };
            // The warm request is an Anthropic Messages body sent straight to the
            // upstream, so warming a non-Anthropic route would post a body the
            // upstream cannot parse.
            if raw.warm && format.is_some_and(|f| f != WireFormat::Anthropic) {
                errors.push(format!(
                    "route \"{name}\": warm = true requires format = \"anthropic\" (cache warming replays an Anthropic Messages request)"
                ));
            }
            match Url::parse(&raw.base_url) {
                Ok(url) if matches!(url.scheme(), "http" | "https") => {
                    if let (Some(format), Some(auth)) = (format, auth) {
                        routes.insert(
                            name.clone(),
                            Route {
                                base_url: raw.base_url.trim_end_matches('/').to_string(),
                                warm: raw.warm,
                                format,
                                models: raw.models.clone(),
                                auth,
                            },
                        );
                    }
                }
                Ok(url) => errors.push(format!(
                    "route \"{name}\": base_url scheme must be http or https, got \"{}\"",
                    url.scheme()
                )),
                Err(e) => errors.push(format!("route \"{name}\": invalid base_url: {e}")),
            }
        }

        // rules: non-empty, every route reference resolves, and the LAST rule is "*"
        // (guarantees totality and forbids dead rules after a catch-all).
        if self.rules.is_empty() {
            errors
                .push("no [[rules]] defined; at least a terminal '*' rule is required".to_string());
        } else {
            for (i, rule) in self.rules.iter().enumerate() {
                if !self.routes.contains_key(&rule.route) {
                    errors.push(format!(
                        "rule #{}: references unknown route \"{}\"",
                        i + 1,
                        rule.route
                    ));
                }
            }
            let last = &self.rules[self.rules.len() - 1];
            if last.model != "*" {
                errors.push(format!(
                    "the final rule must be a catch-all (model = \"*\"), got model = \"{}\"",
                    last.model
                ));
            }
            // Any "*" before the last rule makes the rest dead code.
            for (i, rule) in self.rules.iter().enumerate() {
                if rule.model == "*" && i != self.rules.len() - 1 {
                    errors.push(format!(
                        "rule #{}: catch-all '*' is not last; rules after it are unreachable",
                        i + 1
                    ));
                }
            }
        }
        let rules: Vec<Rule> = self
            .rules
            .iter()
            .map(|r| Rule {
                pattern: Glob::new(r.model.clone()),
                route: r.route.clone(),
            })
            .collect();

        // warming
        let max_cycles = match self.warming.max_cycles.resolve() {
            Ok(v) => Some(v),
            Err(e) => {
                errors.push(e);
                None
            }
        };
        let warming = WarmingCfg {
            enabled: self.warming.enabled,
            idle_threshold_sec: self.warming.idle_threshold_sec,
            warm_interval_sec: self.warming.warm_interval_sec,
            max_cycles: max_cycles.flatten(),
            subagent_active_window_sec: self.warming.subagent_active_window_sec,
            poll_interval_sec: self.warming.poll_interval_sec,
        };

        let strategy = match crate::auth::Strategy::parse(&self.accounts.strategy) {
            Some(s) => Some(s),
            None => {
                errors.push(format!(
                    "accounts.strategy must be best, next-available, or consume-first, got \"{}\"",
                    self.accounts.strategy
                ));
                None
            }
        };
        for (field, value) in [
            ("threshold", self.accounts.threshold),
            ("margin", self.accounts.margin),
        ] {
            if !(0.0..=1.0).contains(&value) {
                errors.push(format!(
                    "accounts.{field} must be between 0 and 1, got {value}"
                ));
            }
        }
        let accounts = AccountsCfg {
            dir: expand_tilde(&self.accounts.dir),
            pool: crate::auth::pool::PoolConfig {
                strategy: strategy.unwrap_or_default(),
                threshold: self.accounts.threshold,
                margin: self.accounts.margin,
            },
        };

        let logs = LogsCfg {
            dir: expand_tilde(&self.logs.dir),
            summary_flush_interval_sec: self.logs.summary_flush_interval_sec,
            session_idle_timeout_sec: self.logs.session_idle_timeout_sec,
        };

        if !errors.is_empty() {
            return Err(errors);
        }

        Ok(Config {
            listen: listen.expect("listen validated above"),
            routes,
            rules,
            warming,
            logs,
            accounts,
        })
    }
}

fn expand_tilde(s: &str) -> PathBuf {
    if s == "~" {
        return home_dir();
    }
    if let Some(rest) = s.strip_prefix("~/") {
        return home_dir().join(rest);
    }
    PathBuf::from(s)
}

fn home_dir() -> PathBuf {
    dirs::home_dir().unwrap_or_else(|| PathBuf::from("."))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_cfg(text: &str) -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, text).unwrap();
        (dir, path)
    }

    const VALID: &str = r#"
        listen = "127.0.0.1:4141"
        [routes.anthropic]
        base_url = "https://api.anthropic.com/"
        warm = true
        [routes.nim]
        base_url = "http://localhost:3000"
        [[rules]]
        model = "claude-*"
        route = "anthropic"
        [[rules]]
        model = "*"
        route = "nim"
    "#;

    #[test]
    fn loads_valid_config_with_defaults() {
        let (_d, path) = write_cfg(VALID);
        let cfg = load(&path).unwrap();
        assert_eq!(cfg.listen.to_string(), "127.0.0.1:4141");
        // trailing slash normalized away
        assert_eq!(
            cfg.routes["anthropic"].base_url.as_str(),
            "https://api.anthropic.com"
        );
        assert!(cfg.routes["anthropic"].warm);
        assert!(!cfg.routes["nim"].warm);
        // warming defaults applied
        assert_eq!(cfg.warming.idle_threshold_sec, 270.0);
        assert_eq!(cfg.warming.max_cycles, Some(4));
        assert!(cfg.warming.enabled);
        // logs defaults + tilde expansion
        assert!(cfg.logs.dir.to_string_lossy().contains(".switchboard/logs"));
        assert!(!cfg.logs.dir.to_string_lossy().starts_with('~'));
    }

    #[test]
    fn routing_first_match_wins() {
        let (_d, path) = write_cfg(VALID);
        let cfg = load(&path).unwrap();
        assert_eq!(cfg.pick_route("claude-sonnet-5").0, "anthropic");
        assert_eq!(cfg.pick_route("gpt-5").0, "nim");
    }

    #[test]
    fn a_request_with_no_model_goes_to_the_anthropic_route() {
        // Observed in a live soak: Claude Code probes `/api/hello`, which carries
        // no model, and the terminal "*" rule shipped it to the NIM upstream.
        // Provider control-plane calls belong on the provider being fronted.
        let (_d, path) = write_cfg(VALID);
        let cfg = load(&path).unwrap();
        assert_eq!(cfg.pick_route("").0, "anthropic");
    }

    #[test]
    fn with_no_anthropic_route_a_model_less_request_falls_back_to_the_terminal_rule() {
        let text = r#"
            listen = "127.0.0.1:4141"
            [routes.nim]
            base_url = "http://x:1"
            format = "openai.chat"
            [[rules]]
            model = "*"
            route = "nim"
        "#;
        let (_d, path) = write_cfg(text);
        let cfg = load(&path).unwrap();
        assert_eq!(cfg.pick_route("").0, "nim");
    }

    #[test]
    fn max_cycles_auto() {
        let text = VALID.replace(
            r#"model = "*"
        route = "nim""#,
            r#"model = "*"
        route = "nim"

        [warming]
        max_cycles = "auto""#,
        );
        let (_d, path) = write_cfg(&text);
        let cfg = load(&path).unwrap();
        assert_eq!(cfg.warming.max_cycles, None);
    }

    #[test]
    fn rejects_non_loopback_listen() {
        let text = VALID.replace("127.0.0.1:4141", "0.0.0.0:4141");
        let (_d, path) = write_cfg(&text);
        let err = load(&path).unwrap_err();
        assert!(matches!(err, ConfigError::Invalid { .. }));
        assert!(err.to_string().contains("loopback"));
    }

    #[test]
    fn rejects_missing_terminal_rule() {
        let text = r#"
            [routes.anthropic]
            base_url = "https://api.anthropic.com"
            [[rules]]
            model = "claude-*"
            route = "anthropic"
        "#;
        let (_d, path) = write_cfg(text);
        let err = load(&path).unwrap_err();
        assert!(err.to_string().contains("catch-all"));
    }

    #[test]
    fn rejects_catch_all_not_last() {
        let text = r#"
            [routes.a]
            base_url = "https://api.anthropic.com"
            [[rules]]
            model = "*"
            route = "a"
            [[rules]]
            model = "claude-*"
            route = "a"
        "#;
        let (_d, path) = write_cfg(text);
        let err = load(&path).unwrap_err();
        assert!(err.to_string().contains("unreachable"));
    }

    #[test]
    fn rejects_unknown_route_reference() {
        let text = r#"
            [routes.anthropic]
            base_url = "https://api.anthropic.com"
            [[rules]]
            model = "*"
            route = "ghost"
        "#;
        let (_d, path) = write_cfg(text);
        let err = load(&path).unwrap_err();
        assert!(err.to_string().contains("unknown route"));
    }

    #[test]
    fn rejects_bad_base_url_scheme() {
        let text = r#"
            [routes.x]
            base_url = "ftp://example.com"
            [[rules]]
            model = "*"
            route = "x"
        "#;
        let (_d, path) = write_cfg(text);
        let err = load(&path).unwrap_err();
        assert!(err.to_string().contains("scheme"));
    }

    #[test]
    fn rejects_bad_max_cycles_string() {
        let text = format!("{VALID}\n[warming]\nmax_cycles = \"lots\"\n");
        let (_d, path) = write_cfg(&text);
        let err = load(&path).unwrap_err();
        assert!(err.to_string().contains("max_cycles"));
    }

    #[test]
    fn missing_file_is_not_found() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nope.toml");
        assert!(matches!(load(&path).unwrap_err(), ConfigError::NotFound(_)));
    }

    #[test]
    fn glob_edges() {
        assert!(Glob::new("*").matches(""));
        assert!(Glob::new("*").matches("anything"));
        assert!(Glob::new("claude-*").matches("claude-sonnet-5"));
        assert!(!Glob::new("claude-*").matches("gpt-4"));
        assert!(Glob::new("*sonnet*").matches("claude-sonnet-5"));
        assert!(Glob::new("*sonnet*").matches("sonnet"));
        assert!(!Glob::new("*sonnet*").matches("claude-opus"));
        assert!(Glob::new("gpt-4o").matches("gpt-4o"));
        assert!(!Glob::new("gpt-4o").matches("gpt-4o-mini"));
        assert!(Glob::new("a*b*c").matches("axxbyyc"));
        assert!(!Glob::new("a*b*c").matches("axxbyy"));
        assert!(Glob::new("claude-*-5").matches("claude-sonnet-5"));
        assert!(!Glob::new("claude-*-5").matches("claude-sonnet-4"));
    }

    #[test]
    fn sample_config_is_valid() {
        let (_d, path) = write_cfg(SAMPLE_CONFIG);
        load(&path).unwrap();
    }

    #[test]
    fn format_defaults_to_anthropic_and_parses_variants() {
        let text = r#"
            [routes.a]
            base_url = "https://api.anthropic.com"
            [routes.b]
            base_url = "http://x:1/"
            format = "openai.chat"
            [routes.c]
            base_url = "http://y:2"
            format = "openai.responses"
            [[rules]]
            model = "*"
            route = "a"
        "#;
        let (_d, path) = write_cfg(text);
        let cfg = load(&path).unwrap();
        assert_eq!(cfg.routes["a"].format, WireFormat::Anthropic);
        assert_eq!(cfg.routes["b"].format, WireFormat::OpenaiChat);
        assert_eq!(cfg.routes["c"].format, WireFormat::OpenaiResponses);
    }

    #[test]
    fn rejects_unknown_format() {
        let text = r#"
            [routes.a]
            base_url = "https://api.anthropic.com"
            format = "gemini"
            [[rules]]
            model = "*"
            route = "a"
        "#;
        let (_d, path) = write_cfg(text);
        let err = load(&path).unwrap_err();
        assert!(err.to_string().contains("unknown format"));
    }

    #[test]
    fn rejects_warming_a_non_anthropic_route() {
        let text = r#"
            [routes.a]
            base_url = "http://x:1"
            format = "openai.chat"
            warm = true
            [[rules]]
            model = "*"
            route = "a"
        "#;
        let (_d, path) = write_cfg(text);
        let err = load(&path).unwrap_err();
        assert!(err.to_string().contains("warm = true requires"));
    }

    #[test]
    fn model_aliases_map_only_listed_names() {
        let text = r#"
            [routes.nim]
            base_url = "http://x:1"
            format = "openai.chat"
            [routes.nim.models]
            "claude-sonnet-5" = "gpt-5"
            [[rules]]
            model = "*"
            route = "nim"
        "#;
        let (_d, path) = write_cfg(text);
        let cfg = load(&path).unwrap();
        let route = &cfg.routes["nim"];
        assert_eq!(route.map_model("claude-sonnet-5"), "gpt-5");
        assert_eq!(route.map_model("claude-opus-5"), "claude-opus-5");
    }

    #[test]
    fn wire_format_endpoints_and_names() {
        assert_eq!(WireFormat::Anthropic.endpoint_path(), "/v1/messages");
        assert_eq!(
            WireFormat::OpenaiChat.endpoint_path(),
            "/v1/chat/completions"
        );
        assert_eq!(WireFormat::OpenaiResponses.endpoint_path(), "/v1/responses");
        assert_eq!(WireFormat::OpenaiChat.as_str(), "openai.chat");
    }
}
